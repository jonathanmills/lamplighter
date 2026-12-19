# Lamplighter release notes

## 1.4.2 (in preparation)

### Bug fixed: modeguard made files setgid

`modeguard_config` has a default `set_mask` of `2000` (setgid), meant for
directories. It was applied to every entry in the policy's scope, as in
Robinhood. A policy on files with only `clear_mask = "0002"` turned 0666
into 2664 and 0777 into 2775, and gave every file without setgid the
status `invalid`. **The default now applies to directories only.**

- A `set_mask` in the configuration works as before, on every type of
  entry. `set_mask = "2000"` gives the old behaviour.
- **If you run modeguard on files without a `set_mask`,** look for
  `Fixing invalid mode` in the daemon's log: each line has the entry's
  old mode, new mode and path. Lamplighter does not remove setgid from
  the files already changed. Do not remove it from every file: some may
  have it on purpose.
- The files' statuses are corrected as scans or changelogs update them.

### New: every policy in the configuration can be listed

`lamplighter -f <config> --list-policies` checks the configuration as
`--test-syntax` does, then prints every policy in it as JSON: scope,
rules, action, triggers, limits, and the file and line of each block. It
runs nothing and does not use the database; database settings are never in
its output.

### Web UI

- **Policies written by hand are shown, read-only**, on the Policy editor
  page ("Defined in configuration files"): what each one does in plain
  words, whether it deletes data or runs a command, and its configuration
  with the file and line. Those who may see the editor's policies see them
  too (the `policy.view` permission: managers, data managers, policy
  editors, approvers and administrators). Commands and their arguments are
  shown: keep passwords out of them. The page shows what the files say
  now; the daemon may still run what it loaded earlier. It needs the
  Policy editor to be enabled.
- **The version is shown** next to the name, and links to that version's
  release notes on GitHub. The name and the logo link to the Overview.

### Upgrading

Upgrade the engine and the web UI **together**, to the same version:
build both source RPMs of this release. Running different versions side
by side is not supported or tested.

## 1.4.1 (2026-12-13)

Web UI changes only: the engine and the tools are as in 1.4.0.

### Web UI

- **Triage is now Activity.** The page shows who is doing I/O on the
  filesystem at any time, not only when something is wrong, so the
  sidebar, the page and its exports say Activity. The page is now at
  `/activity` (`/triage` is gone), its API at `/api/v1/activity`, and
  its permission is `activity.view`. Nothing to change in a site's
  configuration (permissions come with the roles), and saved reports of
  the page's tables are renamed when the web UI upgrades its schema.
- **No more "Robinhood" on the Activity page:** its panels name the
  Lamplighter database and the Lamplighter daemon.
- **A calmer Solar theme:** every color is 10% less saturated, with the
  same hues and lightness; all text keeps WCAG AA contrast.

## 1.4.0 (2026-12-10)

Lamplighter is now written entirely in Rust. The daemon, `lamplighter-diff`,
`lamplighter-undelete`, `lamplighter-rebind` and `lhsmtool_cmd` replace
Robinhood's C programs, as `lux-find`, `lux-du` and `lux-report` did in
1.1.0. The commands, their options, the configuration files, the database
and the output stay the same. Each program was compared side by side with
the C engine on the same input before it replaced it (`doc/RUST-PLAN.md`),
and where the C code was wrong, the Rust code does what is correct.

### What changes for a site

- **Nothing to change in the configuration or the database.** The same
  `/etc/lamplighter.d` files, the same Robinhood 3 schema; `--alter-db`
  upgrades an older schema as before.
- **No more module files.** The status managers and actions (`common`,
  `basic`, `checker`, `alerter`, `modeguard`, `lhsm`, `backup`) are part
  of the programs: the packages no longer install
  `/usr/lib64/lamplighter/librbh_mod_*.so` or
  `/etc/ld.so.conf.d/lamplighter.conf`, and no longer need jemalloc.
- **Not supported:** shook (CEA's, built only with its own library; the
  daemon refuses a configuration that uses it), third-party engine
  modules, and the test module's scheduler. The `recov-tools` and
  `mod-shook` packages are gone; the MDT recovery tools they held were
  never built for a Lustre newer than 2.3.
- **Policies sorted by `last_mdchange` are refused** (`lru_sort_attr`):
  Robinhood's C runs accepted the setting but never acted on any entry.
  Use `last_access`, `last_mod`, `creation` or `size`.

### Bugs fixed

The Rust engine fixes the C engine's bugs rather than copying them; all of
them are listed in `doc/RUST-PLAN.md` ("C bugs fixed in the Rust code"),
each with the case that checks it. Among those that matter most to sites:

- **Actions act only on the entry they selected.** A deletion
  (`common.unlink`, `common.rmdir`, `common.move`) checks the entry's
  identity in its directory and leaves alone a file that has taken its
  name since; so does `lamplighter-diff --apply=fs`, which removed
  whatever the path named. `lamplighter-diff --from-backend` no longer
  removes the entry it failed to bring back.
- **`--check-thresholds --target` no longer runs a policy's actions**,
  OST runs no longer stop early, and the checks of outstanding actions
  run once per interval (they ran at every trigger pass).
- **`--alter-db`** adds missing columns in the right order, and sets a
  changed default where the values were NULL (it said it did, and did
  not).
- **`lamplighter-undelete` from a backup backend** stores a recovered
  link's content (it stored it empty) and sets a recovered directory's
  mode (it could set 0); **`lamplighter-rebind`** keeps the values it is
  given (`backup.backend_path=...` reached the backend empty, the rebind
  failed and the command still exited 0).

### Not tested on real hardware yet

- **Lustre/HSM and backup** (the `lhsm` and `backup` status managers,
  their archive, release, removal, undelete and rebind) were proven
  against the C engine on a stand-in Lustre only: the test filesystem has
  no HSM.
- **`lhsmtool_cmd`** was translated but only its command line, its
  configuration and its start-up errors were compared with C: the
  stand-in has no copytool protocol.
- **The daemon on a real Lustre filesystem** is next: the test-node kit
  (`rust/nodekit`) compares it with the 1.3.4 C engine on a test node,
  phase by phase, without touching production data. Bugs found there ship
  as 1.4.x.

### Upgrading from 1.3.x

Rebuild the engine's source RPM (it now needs `rust-toolset`,
`glib2-devel`, `zlib-devel` and `mariadb-connector-c-devel`; no longer
bison, flex or jemalloc) and `dnf upgrade`; the daemons restart on their
own. The web UI needs no change.

### How 1.4.0 was tested

- The side-by-side tests (`devenv.sh rust-test`) on a build from scratch
  with the new `configure`: the tools and the command lines, 3665 of 3665
  cases; the engine, 415 of 415 POSIX steps and 197 of 197 Lustre steps
  (scans, changelogs, policy runs, `lamplighter-diff`, `-undelete` and
  `-rebind`), the fixed ones checked against the correct result instead
  of C's; the Lustre build's cases, 480 of 480; the changelog replays, 22
  of 22 for C and for Rust; configuration fuzzing, 60,000 mutants with no
  difference.
- The test-node kit on the stand-in Lustre (`devenv.sh nodekit-test`),
  with its C reference given by `c_libdir` as from an unpacked package.
- The web UI's tests (443 passed; the Policy Editor's syntax checker is
  now the Rust daemon), the Checkmk plugin's (22 passed) and the smoke
  test (19 passed, after a scan of the dev data by the Rust daemon).
- Both source RPMs built, rebuilt and installed from a clean clone in a
  fresh Rocky Linux 9.7 container; the installed programs run and link
  only GLib, MariaDB's client, zlib and the C library.

## 1.3.4 (2026-12-09)

A fix in the web UI's jobstats, and the Rust policy engine's progress.
The C daemon, `lux-find`, `lux-du` and `lux-report` behave as in 1.3.3.
The next release, 1.4.0, is planned to replace all of the C code with
Rust: the daemon, `lamplighter-diff`, `-undelete` and `-rebind`, and the
Lustre tools.

### Web UI: the Prometheus jobstats source counts exactly (issue #2)

- **Jobs first seen in a scrape are no longer lost.** With
  `jobstats.source: prometheus`, a job that appeared on a target with its
  activity already done (a short job between two scrapes, or one Lustre
  had dropped and recreated) counted nothing: Prometheus' `increase()`
  takes a series' first value as a baseline. Such a job now counts from
  zero, as the spool source does.
- **No more extrapolated, fractional figures.** Each run now stores each
  counter's exact change since the previous run, so consecutive runs add
  up to the counter's real change, and both sources give the same
  figures for the same activity.
- **A failed scrape never counts lifetime totals.** A job's figures count
  from zero only if its scrape target was up at the start of the
  interval; after an outage, that interval is lost, as with a gap in the
  spool. Two new settings (`jobstats.prometheus.up_selector`, default
  `up`, and `up_match_labels`, default `[job, instance]`) are for sites
  that relabel their scrape targets.

### The Rust policy engine (test programs only, not installed)

The Rust engine now runs policies: their configuration, the triggers,
dry runs, and every action Lamplighter ships (those that change no data,
those that copy, those that delete), in one-shot runs and in the daemon.
Each part is compared side by side with the C engine
(`doc/RUST-POLICY-RUNS.md`). Twenty-one C bugs it fixes rather than
copies are listed in `doc/RUST-PLAN.md`, among them:
`--check-thresholds --target` running a policy's actions, OST runs that
stopped early, and a deletion acting on whatever file had taken the
selected one's name. None of this is in the packages yet: the C daemon
still runs.

For testers, `rust/nodekit` is a kit that compares the Rust engine with
the installed C one on a real Lustre test filesystem, run by hand, phase
by phase, without touching production data (`rust/nodekit/README.md`).

### Upgrading from 1.3.x

Rebuild both source RPMs and `dnf upgrade`; the daemons restart on their
own. Nothing changes in the configuration, the Robinhood database or the
web UI's schema. Sites using `jobstats.source: prometheus` get the exact
counting above with no change to their settings.

### How 1.3.4 was tested

- The side-by-side tests (`devenv.sh rust-test`): the tools and the
  configuration, 3402 of 3402 cases; the engine, 402 of 402 POSIX steps
  and 164 of 164 Lustre steps (the policy runs among them); the Lustre
  build's configuration cases, 434 of 434; the changelog replays, 22 of
  22 for C and for Rust; configuration fuzzing, 60,000 mutants with no
  difference.
- The test-node kit on the stand-in Lustre (`devenv.sh nodekit-test`):
  every phase and every refusal.
- The web UI's tests (454 passed), the Checkmk plugin's (22 passed) and
  the smoke test (19 passed).
- Both source RPMs built, rebuilt and installed from a clean clone in a
  fresh Rocky Linux 9.7 container; the web UI package's install test
  passes.

## 1.3.3 (2026-12-08)

Fixes in the read-only tools from the Rust work, and a new theme for the
web UI. The Rust code now fixes the C code's bugs instead of copying
them (`doc/RUST-PLAN.md`, "C bugs fixed in the Rust code"); the C daemon
is unchanged.

### `lux-find`, `lux-du` and `lux-report`

- **A comment on the last line of a configuration file** no longer
  stops the tools with a syntax error when the file has no final
  newline.
- **Configuration values longer than 1023 bytes** (a long command, say)
  keep their length; they were cut, silently.
- **Fileclass checks:** a fileclass that names itself is an error ("refers
  to itself"; it was accepted and matched nothing); a fileclass named
  twice as a target of one rule is an error; names longer than 127 bytes
  compare correctly; an invalid `modeguard_config` mask keeps the
  default instead of the digits read before the error; a second policy
  with an attribute-less status manager (two `basic` policies, say)
  loads.
- **An entry listed after one that vanished meanwhile** comes with its
  attributes (it came with none).
- **A filesystem path longer than 511 bytes** can be recorded in the
  database's variables (`VARS`); the limit is the column's, 65,535 bytes.

### A Solar theme for the web UI

A fourth theme, warm from edge to edge: a sunflower. Choose it in the
user menu (Dark · Light · Blue · Solar); the choice is remembered and
applied before the page first draws.

- Faint warm yellow surfaces, a petal-yellow sidebar inked in the brown
  of the flower's disc, brown buttons and selections, and purple links.
- Charts lead with orange, soft purple and faded red, with teal and blue
  between the warm hues so neighbouring series stay apart, also for
  colour-blind readers.
- Text contrast is checked: 14.1:1 for text, 7.9:1 for links, and at
  least 5.0:1 for the sidebar's labels.
- Dark, Light and Blue look exactly as before.
- **Known issue (as for Blue):** the sign-in page, which the server draws
  before a theme is known, uses the dark styling in every theme.

### Upgrading from 1.3.x

Rebuild both source RPMs and `dnf upgrade`; the daemons restart on their
own. Nothing changes in the configuration, the Robinhood database or the
web UI's schema.

### How 1.3.3 was tested

- The side-by-side tests (`devenv.sh rust-test`): 3052 of 3052 cases,
  the fixed ones checked against the correct result instead of C's;
  configuration fuzzing (40,000 mutants) with every difference explained
  by a fix, each fix reached; the Lustre build's 100 of 100.
- Both source RPMs built, rebuilt and installed from a clean clone in a
  fresh Rocky Linux 9.7 container; the web UI package's install test and
  the smoke test pass.

## 1.3.2 (2026-12-07)

Two packaging fixes, found when 1.3.1 was installed on a real system.

- **`lux-find`, `lux-du` and `lux-report` find their configuration in
  `/etc/lamplighter.d`.** Since 1.1.0, when the Rust tools came in, an
  installed tool looked in `/usr/etc/lamplighter.d` and needed `-f` to
  run ("No config file (or too many) found matching
  /usr/etc/lamplighter.d/*.conf"). The C build turned configure's default
  `/usr/etc` into `/etc`; the Rust build was given the raw value. The
  tests always pass `-f`, so they never saw it; the package test now
  runs each tool without it.
- **An upgrade restarts the running daemons** (`lamplighter@<fs>`) with
  the new binary. Before, an upgrade left a daemon running the old
  binary, or stopped. Upgrades *to* 1.3.2 already restart them: the
  restart runs from the new package.

### Upgrading from 1.3.0 or 1.3.1

Rebuild the engine's source RPM and `dnf upgrade`; the daemons restart
on their own. Nothing changes in the configuration, the Robinhood
database or the web UI.

### How 1.3.2 was tested

- The engine's source RPM built, rebuilt and installed from a clean clone
  in a fresh Rocky Linux 9.7 container: each tool, run without `-f`,
  looks in `/etc/lamplighter.d` (the same check fails on the 1.3.1
  packages), and the man pages and links are in place.
- The restart on upgrade, on a real system: the 1.3.1 to 1.3.2 upgrade
  restarted the running `lamplighter@<fs>` service.

## 1.3.1 (2026-12-07)

Bug fixes in the read-only query tools, `lux-report` and `lux-find`.
They come from the Rust work: where the C code's behaviour was wrong, the
Rust code now does what is correct, and each fix is tested against the
correct result (`doc/RUST-PLAN.md`, "C bugs fixed in the Rust code").
The C daemon is unchanged.

### `lux-report`

- **Logs where the configuration says.** Its log lines went to stderr,
  as in 1.1 to 1.3.0, instead of the configured `Log::log_file`.
- **`--deferred-rm` (`-R`) lists the removed entries** of a filesystem
  without Lustre. It listed nothing: the C code read their keys as
  Lustre FIDs.
- **`--next-maintenance` handles dates after 2038.** A date set for 2099
  read back as 1963, "in the past: no effect".
- **`--top-dirs --count-min` works.** It failed with an SQL error.
- **A failed query of the removed entries logs MariaDB's whole message**,
  not its first 3 characters.

### `lux-find`

- **`-exec` keeps a command's last output line whole** when it does not
  end with a newline (`noeol` was printed as `noeo`).
- **`-printf` directives no longer inherit the previous one's time
  format**: in `%RC{%d}|%TY`, `%TY` prints the year, not a literal `%Y`.
- **The root as the only argument** sends each condition once in its SQL
  (they were repeated; the result was the same).

### Upgrading from 1.3.0

Rebuild the engine's source RPM and `dnf upgrade`. Nothing changes in the
configuration, the Robinhood database or the web UI.

### How 1.3.1 was tested

- The side-by-side tests (`devenv.sh rust-test`): 3045 of 3045 cases
  identical, the fixed ones checked against the correct result instead of
  C's; the scan cases, configuration fuzzing (40,000 mutants, no
  difference), the Lustre build's 100 of 100.
- The engine's source RPM built, rebuilt and installed from a clean clone
  in a fresh Rocky Linux 9.7 container; the web UI package's install test
  and the smoke test pass.

## 1.3.0 (2026-12-07)

### `lamplighter-report` is now `lux-report`

The three read-only query tools now share one prefix: `lux-find`,
`lux-du` and **`lux-report`**, all in `/usr/bin` (man section 1). Nothing
else changes: the same options, output and exit codes.

- **The old name keeps working.** `/usr/sbin/lamplighter-report` is a
  link to `lux-report`, and `man lamplighter-report` shows its page.
  `rbh-report` (in `lamplighter-compat`) also points to `lux-report`.
- **Scripts and cron jobs** need no change, but should move to
  `lux-report`: the old name will be dropped from the main package in a
  later release, and stay only in `lamplighter-compat`.
- **Who can run it:** like `lux-find` and `lux-du`, anyone who can read
  the configuration file and its database password. Installing it in
  `/usr/bin` gives no one new access.

### Upgrading from 1.2

Rebuild both source RPMs and `dnf upgrade` the packages, as for 1.2.0.
Nothing changes in the configuration, the Robinhood database or the web
UI's schema. Restart `lamplighter@<fs>` and `lamplighter-webui`
afterwards.

### How 1.3 was tested

- The side-by-side tests of the Rust tools, now run as `lux-report`
  (`devenv.sh rust-test`: 3032 of 3032 cases identical, the Lustre
  build's 100 of 100), and the smoke test, with the naming check.
- The engine's source RPM built, rebuilt and installed in a clean Rocky
  Linux 9.7 container exactly as the README says: `/usr/bin/lux-report`,
  `/usr/sbin/lamplighter-report` and `rbh-report` resolve to it, and both
  man pages are in the package. The web UI package's install test passes
  (`webui/packaging/test-rpm.sh`).

### Also in this release

The engine's Rust work (`rust/5-scan`) continues on its own branch; none
of it ships in 1.3.0. A bug found there is still open: `lux-report`, like
`lamplighter-report` in 1.1 and 1.2, writes its log lines to stderr,
where the C tool wrote to the configured `Log::log_file`. It will be
fixed in a 1.3.x release.

## 1.2.0 (2026-12-06)

Lamplighter 1.2 brings the **Policy Editor**: policies created, previewed
and approved in the web UI, never by editing configuration by hand. It also
brings **roles that say exactly who can delete data**, and the engine fixes
found on the first runs on a real Lustre filesystem (prepared as 1.1.1,
which was never released: they ship here).

### Who can delete data

Two principles, and a chart (`doc/ROLES.md`, and in the README):

1. **Every user may always delete their own files.** It is their right
   under the filesystem's permissions, whatever their web UI role, and
   Lamplighter never takes it away or asks anyone's approval. Today they
   do it with `rm`; a self-service way from the web UI, done as the user so
   the filesystem still decides, is planned (`doc/BACKLOG.md`, item 12).
2. **Deleting files owned by others takes two people.** A data manager
   identifies what to delete, and management confirms it. No one can delete
   a file directly from the web UI.

New roles: `manager` (sees everything, changes nothing), `approver` and
`management-approver`; data managers now draft policies. **Admins do not
confirm deletions** unless a site maps them to an approver role. The chart
in `doc/ROLES.md` is checked against the code on every test run.

### New: the Policy Editor

Create, change and delete policies in the web UI (Data › Policy editor),
without editing configuration files by hand. Design and test plan:
`doc/policy-editor.md`.

- **Hand-written configuration is never edited.** Each policy made in the
  UI is stored in the web UI's own schema (`lamplighter_webui`, migrations
  009 to 013) and written to its own file in `/var/lib/lamplighter/policies.d/`.
  The site's configuration pulls them all in with one line:
  `%include "/var/lib/lamplighter/policies.d/index.conf"`. The package
  creates that index empty, so the line can be added at once.
- **Checked twice:** by one schema as you type (only declared fields and
  values; strings can never escape their place in the syntax), then by the
  engine's own parser (`lamplighter --test-syntax`) against the whole
  configuration, on a scratch copy in which every `password_file` points at
  a dummy: the web UI never needs Robinhood's database password.
- **Types:** `report` (logs what matches, changes nothing), `purge`
  (Robinhood's `cleanup` template: `common.unlink`), `rmdir` (Robinhood's
  `rmdir_empty`: `common.rmdir` on empty directories, never recursive) and
  `checksum` (Robinhood's `check.inc`, with the shipped
  `lamplighter-cksum.sh`) and `archive` (Robinhood's `lhsm_archive`, Lustre
  HSM, with an optional `archive_id`). A rule of a destructive type needs at least one
  condition.
- **Types that change Robinhood's schema** (checksum, archive): written only once
  their columns exist, or once an operator stages the change for a
  maintenance window (`lamplighter --alter-db`, steps shown on the page);
  disabling keeps the definition, and deleting or changing the type must be
  confirmed. The daemon is never left unable to start without an operator
  having confirmed it.
- **Two-person approval for purges and rmdir.** A saved one is a draft; the files
  keep the last approved revision until management (`policy.approve_large`)
  who wrote no part of the change reviews its diff and confirms it.
  Disabling or deleting one takes effect at once.
- **Impact preview:** files and bytes a policy would select, from a
  histogram the collector now keeps (`collector.impact_hist`, one more
  parallel pass, 4.8 s at 10 million entries), exact on band edges and a
  range otherwise; and "Count by sampling", a bounded stratified sample.
  Neither scans `ENTRIES` on a request.
- **Reconcile** keeps the files equal to the stored policies: missing files
  rewritten, changed ones copied to history and rewritten, unknown ones
  quarantined, never deleted; an identity guard against restored copies;
  adoption of editor-written files. Old history copies are pruned
  (`policy_editor.history_keep_days`, `history_keep_min`).
- **Off by default, and report-only until writes are enabled**
  (`policy_editor.enabled`, `policy_editor.write_enabled`). SIGHUP does not
  reload policies in the engine, so after a change the daemon is restarted.
- **Permissions:** `policy.view`, `policy.edit`, `policy.reconcile`,
  `policy.approve`, `policy.approve_large`; roles `policy-editor`,
  `approver` and `management-approver`; data managers draft policies.
- **Who approves:** data managers identify what to delete (they draft
  policies); management confirms it (`management-approver`, usually mapped
  with the new read-only `manager` role, which sees everything and changes
  nothing). With `policy_editor.approval.peer_approval` a site may let an
  `approver` confirm small, bounded policies (their per-run limits times
  the most runs a day their triggers allow, at most 100,000 entries and
  10 TB a day by default); an optional ceiling refuses
  anything above it. Admins do not approve unless mapped to an approver
  role.
- **Packaging:** the `lamplighter-webui` RPM owns
  `/var/lib/lamplighter/policies.d` (and its history and quarantine
  directories), and the service may write only there.
- **Not yet tested on a real filesystem.** Everything was tested in the
  development environment, including a purge approved by a second person
  and run by the real daemon, which deleted exactly the 2,688 files the
  preview predicted, and an rmdir that removed exactly the 40 predicted
  directories. Archive was checked by the Lustre build of the engine's
  parser but has not run on Lustre HSM. Part 2 of `doc/policy-editor.md`
  is the first real-world test; its findings will be fixed in 1.2.x patch
  releases.

### Fixes (prepared as 1.1.1)

- **Lustre builds failed in the Rust `lamplighter-engine` crate.**
  `rpmbuild --rebuild --with lustre` of the 1.1.0 SRPM stopped with ten
  compile errors (`no field fs_key on type EntryId`): configure passed
  the Lustre, FID and changelog features to the other Rust crates but
  not to `lamplighter-engine`, which is new in 1.1.0. Configure now
  passes them to that crate too. POSIX builds were not affected. Found
  on the first build on a real Lustre 2.17 host (Rocky 9.7, x86-64).
- **`lux-du -s` of the filesystem's root nearly doubled its figures.**
  With the root among its arguments, sum mode counted the whole
  filesystem (one bulk query), then walked the root again and added
  everything below its own entries a second time: on a real filesystem,
  7,313 entries for 3,661. Sizes (`-b`), disk usage, counts (`-c`), the
  details (`-s -d`), type, user and group filters were all affected;
  sums of subdirectories, `-d` and the default mode were not. The bug
  came from Robinhood's `rbh-du`, which the C and Rust `lux-du` both
  reproduced. Sum mode is now the total of the per-argument figures, as
  documented. Found on a real Lustre 2.17 filesystem.
- **Entries migrated to another MDT (`lfs migrate -m`) were recorded
  under a directory that no longer exists.** A migration gives the
  directory and the files in it new FIDs. The changelog reader took the
  parent from each MIGRT record, but for an entry inside a migrated
  directory that is the directory's *old* FID: the entry's name pointed
  at a directory gone from the database, so `lux-find` did not list it
  and its path showed as a raw FID. The old FIDs also stayed in the
  database until a scan, and what Lamplighter knew about the entries
  (their policy status, fileclass, creation time) was lost. The daemon
  now moves a migrated entry to its new FID, with everything known about
  it and its children's names, and reads its name and parent from the
  filesystem rather than from the record. What it knew is kept even when
  a later record about the new FID, from the MDT the entry moved to, is
  read before the migration's, while what derives from the entry's
  attributes (a status manager's status, such as modeguard's) is computed
  again: a `chmod 666` read before the migration's record could otherwise
  leave a world-writable file marked `ok` until the next scan. The bug came from Robinhood's changelog
  reader. Found on a real Lustre 2.17 filesystem with 4 MDTs.
- **Names under a striped directory's stripe objects.** In a striped
  directory (DNE: `lfs mkdir -c`, or any directory after `lfs migrate
  -m`, which leaves it with one stripe), an entry's link EA names the
  stripe object holding it as its parent, not the directory's master
  FID. Wherever Lamplighter read a name and parent from the link EA (a
  migration, or a path refresh, including before a policy acts), it
  stored that stripe FID, giving the entry a second name row under a
  directory unknown to the database (a raw-FID path, depth -1) until the
  next scan. The link EA's parent is now resolved to the directory's
  master FID (cached, so each directory costs one lookup).

- **Changelog clears that cannot advance are no longer errors.** The MDT
  refuses a clear below the reader's pointer (`-EINVAL`). The daemon now
  only moves its acknowledged record forward and skips clears that would
  not advance it; a refusal (the records were cleared further by another
  process using the same reader id) is counted and reported at verbose
  level once a minute, instead of an ERROR line and a pipeline error per
  record (923 in 97 seconds on a busy MDT).
- **systemd: a clean stop is no longer a failure, and the service can be
  enabled.** The daemon exits with 143 (128 + SIGTERM) after a stop, as
  Robinhood's does; the units now accept it (`SuccessExitStatus=143
  SIGTERM`), have an `[Install]` section (`systemctl enable
  lamplighter@<fs>` starts it at boot), and start after the network and
  a local MariaDB.
- **The daemon's logs are rotated, and their directory exists.** The
  packages now install `/etc/logrotate.d/lamplighter` (weekly, or at 500
  MB, eight kept, compressed) for the templates' log paths, and own
  `/var/log/lamplighter` (mode 0750), which a site had to create by hand
  before the daemon would log anything. A site that logs elsewhere must
  adjust the snippet's paths.

- **Web UI: the collector no longer stops on a filesystem with hard
  links** (GitHub issue #1). `NAMES` has one row per name, and the
  directory rollup assumed one per entry: a single hard-linked file made
  every nightly run fail, leaving no Overview, age histogram, usage
  snapshot or directory totals. A hard-linked file is now counted once,
  under the smallest parent id among its names whose parent is a known
  directory, so the totals match `du` and the engine's tools on the whole
  filesystem (documented in `webui/packaging/README.md`). This also
  fixes a quieter error: with a replica's covering index on `NAMES`, a
  hard-linked file was counted once per link. Stale `NAMES` rows follow
  the same rule and are logged instead of stopping the run.

### Upgrading from 1.1

- **Web UI:** database migrations 009 to 013 (the editor's tables) run
  when the service starts. The Policy Editor stays off until
  `policy_editor.enabled`, and writes no files until
  `policy_editor.write_enabled`; see the commented block in
  `config.yaml.example`. The collector keeps one more histogram for the
  impact preview (`collector.impact_hist`, on by default).
- **Roles:** map your data managers' managers to
  `[manager, management-approver]` if the editor will delete data
  (`doc/ROLES.md`). Existing mappings keep working; `data-manager` gains
  policy drafting.
- **Engine:** the systemd units changed (clean stops, an `[Install]`
  section): run `systemctl daemon-reload`, and `systemctl enable
  lamplighter@<fs>` to start it at boot. The packages now own
  `/var/log/lamplighter` and install `/etc/logrotate.d/lamplighter`.

### Packages

- `lamplighter-1.2.0-1.el9.src.rpm`: the engine and its subpackages
  (among them `lamplighter-compat`).
- `lamplighter-webui-1.2.0-1.el9.src.rpm`: the web UI.
- `lamplighter-1.2.0.mkp`: the Checkmk plug-in, for Checkmk Pro 2.5.0 or
  later.
- `SHA256SUMS` for all three.

The source RPMs are architecture neutral: `rpmbuild --rebuild` them on an
x86-64 or ARM RHEL 9 build host. Binary packages for four platforms are
still planned (`doc/BACKLOG.md`, item 11).

### How 1.2 was tested, and what is not tested yet

- **Tested:** in the development environment (Rocky 9.7, MariaDB 10.5,
  OpenLDAP, Keycloak 26): the smoke test, the web UI back-end tests (452),
  the Checkmk plug-in tests, and the Policy Editor end to end with the real
  daemon (purge, rmdir and checksum). Every Policy Editor branch had at
  least one code review, and every finding was fixed with a test. The
  engine fixes come from the first runs on a real Lustre 2.17 filesystem
  (4 MDTs). The packages are built and installed in clean Rocky 9.7
  containers.
- **Not tested yet:** the Policy Editor on a real filesystem (first test
  planned), archive on Lustre HSM, and a database at the sizes Lamplighter
  is designed for. Bugs found will be fixed in 1.2.x patch releases.

## 1.1.0 (2026-12-02)

### A Blue theme for the web UI

A third theme, a cool middle ground between Dark and Light. Choose it
in the user menu (Dark · Light · Blue); the choice is remembered and
applied before the page first draws.

- The lightest blues are the surfaces, and Carolina Blue fills buttons
  and selections. The sidebar runs from medium blue to deep navy, with
  the lamp lit in amber.
- Charts and bars, drawn in blue in the other themes, use purple and
  orange here, so they stand out from the blue panels.
- Text contrast is checked: 12.7:1 for text, 5.9:1 for links, and at
  least 4.5:1 for the sidebar's labels.
- Dark and Light look exactly as before.
- **Known issue:** the sign-in page, which the server draws before a
  theme is known, uses the dark styling in every theme.

### lux-find, lux-du and lamplighter-report are now written in Rust

The first Lamplighter tools to move from Robinhood's C code to Rust
(`doc/RUST-PLAN.md`, stages 2 to 4). They are translations, not
rewrites: the same options, output, messages and exit codes as the C
`lux-du`, `lux-find` and `lamplighter-report` of Lamplighter 1.0, proven
side by side on the same database, down to the SQL they send. They ship
in both packages, in place of the C binaries.

- **Lustre:** the Lustre parts are in the Rust tools too: FID arguments,
  the `STRIPE_INFO` and `STRIPE_ITEMS` schema checks, `lux-find -ost`,
  `-pool`, `-projid`, `-lsost`, `%Ro` and `%Rp`. They are proven against
  the C Lustre build (Lustre 2.17 client libraries), but with a stand-in
  for a mounted Lustre: the calls that need one (the mount table, FIDs
  from paths, paths from FIDs) get the same made-up answers on both sides.
  They have not yet run on a real Lustre filesystem.
- **`lux-find -printf` time directives without braces now work.**
  `%TY`, `%Tc`, `%AT` and the like printed garbage in the C `lux-find`
  (an uninitialized pointer); they now print the time as documented.
  An invalid `-printf` format now exits with an error message instead
  of crashing.
- **Unknown users and groups** in policy conditions (with
  `uid_gid_as_numbers`) no longer stop `lux-du`, `lux-find` or
  `lamplighter-report`: they report them and go on, since they never act
  on files. An unknown name given to `lamplighter-report -u` (with
  `uid_gid_as_numbers`) is now reported instead of matching whatever id
  was in memory. The daemon still refuses to start
  on them (the C code used whatever id was in memory).
- **Database:** Lamplighter requires MySQL or MariaDB; the Rust tools use
  the same client library as the C ones (libmariadb).

### Behind the scenes

- **Work on a Rust engine has started** (`doc/RUST-PLAN.md`, stage 5):
  the list manager's writes and the POSIX scanner and pipeline, proven
  identical to C in side-by-side tests. It is built only as test
  programs: nothing in 1.1 runs it, and the daemon is unchanged.

- **The README** shows the Blue theme next to the Dark and Light
  screenshots.
- **Dev environment:** `webui/devenv/devenv.sh all` and `docshots` work
  again when the script is started by a relative path (they ran
  themselves by a path that no longer resolved). `devenv.sh rust-test`
  needs a normal clone: from a git worktree, its side-by-side step
  cannot find the repository inside the container.

### Packages

- `lamplighter-1.1.0-1.el9.src.rpm`: the engine with the Rust
  `lux-find`, `lux-du` and `lamplighter-report`, and its subpackages
  (among them `lamplighter-compat`).
- `lamplighter-webui-1.1.0-1.el9.src.rpm`: the web UI.
- **New in 1.1:** the Checkmk plug-in as an MKP
  (`lamplighter-1.1.0.mkp`, for Checkmk Pro 2.5.0 or later), attached to the
  release, so sites no longer build it themselves.
- `SHA256SUMS` for all three.

The source RPMs are architecture neutral: `rpmbuild --rebuild` them on
an x86-64 or ARM RHEL 9 build host.

**Binary packages are planned** for a later release, for exactly four
platforms: Enterprise Linux 9 and 10 (RHEL, Rocky, Alma), the latest
Debian, and the latest Ubuntu LTS, on x86-64 and ARM
(`doc/BACKLOG.md`, item 11). Until then, build the RPMs from the
source RPMs as above.

### How 1.1 was tested, and what is not tested yet

- **Tested:** in the development environment (Rocky 9.7, MariaDB 10.5,
  OpenLDAP, Keycloak 26) on a sample tree of 24,513 entries: the smoke
  test, the web UI back-end tests, the Checkmk plug-in tests against
  Checkmk's real APIs, and the Rust tools side by side with the C tools
  of 1.0.0 (POSIX and Lustre builds, every case identical). The
  packages are built and installed in clean Rocky 9.7 containers.
- **Not tested yet:** a real Lustre filesystem, and a database at the
  sizes Lamplighter is designed for (billions of entries). Scale
  figures so far come from synthetic databases in the development
  environment. Testing on a real, large Lustre filesystem is planned;
  bugs it finds will be fixed in 1.1.x patch releases.

## 1.0.0

The first release of Lamplighter, a fork of the **Robinhood Policy
Engine 3.2.0** by CEA. Robinhood's scanner, changelog reader, pipeline
and policy engine are kept as they are; Lamplighter's work is around
them: a new web UI, monitoring through Checkmk, modern packaging, and a
consistent name. Our thanks go to CEA and every Robinhood contributor.

### Compatibility with Robinhood

- **The same database schema.** An existing Robinhood 3 database works
  unchanged, and so does a `mysqldump` of one.
- **The same configuration format.** A Robinhood configuration file
  works when copied to `/etc/lamplighter.d/`. Command names in `cmd()`
  actions that Lamplighter renamed are reported by
  `lamplighter-config check`.
- **Upgrades replace Robinhood 3 packages** by name (`robinhood-lustre`,
  `robinhood-posix`, `robinhood-adm`).
- **Robinhood's command names**, for existing scripts, come from the
  optional `lamplighter-compat` package.
- One Lamplighter installation per filesystem, as with Robinhood.

See `doc/COMPATIBILITY.md` and `doc/NAMING.md`.

### Names

- Tools for any user, in `/usr/bin`: `lux-find`, `lux-du`.
- Everything else is `lamplighter`: the daemon and its systemd unit,
  the administration tools in `/usr/sbin`, `/etc/lamplighter.d`, and
  the packages.

### The web UI (`lamplighter-webui`)

It replaces Robinhood's PHP GUI (`gui_v3`), and is feature-complete
with it. It is written in Python (FastAPI) and React, and needs no PHP.

**Pages:**
- **Overview:** Robinhood's status (changelog, last scan), usage,
  collector runs.
- **Users & groups:** usage per owner and group from Robinhood's
  accounting, each owner's page with history and data age, and the
  largest users or groups stacked over time.
- **Triage:** "the filesystem is slow, who is doing what?" Lustre
  jobstats (busiest jobs, Lustre targets, metadata and I/O over 15
  minutes to 24 hours) next to what Robinhood knows. Jobstats come from
  a spool directory, or from Prometheus. No job scheduler is needed;
  scheduler details are an optional plug-in hook, off by default.
- **Cold data:** the oldest, largest and least-used data, the coldest
  directories, and their owners to contact, for purging or moving to
  cold storage.
- **Fileclasses & policies:** entries and volume per Robinhood
  fileclass and policy status.
- **Search:** files by owner, group, name, size and age, within a
  directory tree. With the optional replica indexes, the whole
  filesystem can be searched too.
- **Browse:** directory trees with subtree totals. People with the
  `user` or `viewer` role browse their own files only.
- **Reports:** any table on a schedule (hourly, daily, weekly), as a
  history with custom and stacked graphs, and optional email to
  permitted recipients through the site's mail relay.
- **Exports:** every table downloads as CSV or JSON.
- **Administration:** directory (LDAP) settings and tests, access
  control, and the audit log.

**Access:**
- Sign-in with OpenID Connect (Keycloak) or a direct LDAP bind.
- Identity and groups come from LDAP (RFC 2307 or 2307bis, TLS
  required).
- Roles (`user`, `viewer`, `data-manager`, `admin`) map to LDAP groups,
  and are enforced in the API.
- Every sign-in, denial, view of personal data, export and report is
  audited (journald, plus a copy in the database).

**Background jobs** (systemd timers):
- `lamplighter-collector` pre-computes data ages, directory totals and
  policy counts from Robinhood's database (ideally a replica).
- `lamplighter-jobstats` reads jobstats every minute.
- `lamplighter-reports` runs the scheduled reports.

### Monitoring with Checkmk

Checkmk Pro is the tool for fault detection and alerting. A special
agent and rulesets for Checkmk 2.5 (an MKP, `lamplighter-1.0.0.mkp`)
poll the web UI's monitoring endpoint. Nothing is installed on the
Robinhood host. All thresholds live in Checkmk; Robinhood's alert
policies are used as classifiers only.

### Packaging

- **Source RPMs**, `lamplighter` and `lamplighter-webui`.
  `rpmbuild --rebuild` builds them on a Linux host. Rocky Linux 9 is the
  reference. The sources are architecture-neutral; the 1.0.0 packages
  were built and tested on ARM64 (aarch64). The engine's Lustre package
  needs Lustre's client development packages on the build host; the
  release check built the POSIX package.
- **The web UI's RPM** carries its own Python environment and the built
  front end. Node.js is needed only on the build host.

### Scale: what was measured, and where

Lamplighter is designed for Lustre filesystems beyond 100 PB (5 to 20
billion entries). **Every measurement so far comes from a development
environment on a laptop, with synthetic databases of up to 10 million
entries. None was made on production hardware or on a real Lustre
filesystem.** Treat the figures below as evidence of the design, not as
production guarantees. `lamplighter-scale` reproduces them on your own
hardware.

At 10 million entries:
- **Web pages** take 0 to 10 ms, and do not grow with the number of
  files.
- **The collector** went from 381 s to 41 s, with:
  - parallel scans by primary-key range
  - a scratch schema for the parallel directory rollup
  - the optional replica index on `NAMES (id, parent_id)`
- **Whole-filesystem search** by owner and size takes 0.38 s with the
  replica indexes (`lamplighter-config replica_indexes`). Without them,
  it stops at its 20-second limit.
- **Jobstats storage** was tested at 2,000 running jobs on 300 targets:
  0.3 s to store a snapshot, and 0.12 to 0.64 s for the triage view.

**Projected for 10 billion entries** (not measured): the replica indexes
need about 2.5 TB and a build of many hours.

`doc/webui-design.md` (Scale) has the details.

### Known limits

- **Production hardware:** see above. Testing at production scale is
  planned after 1.0 (`doc/BACKLOG.md`, item 6).
- **The engine is Robinhood 3.2.0's C code**, unchanged. An
  incremental move to Rust is planned after 1.0 (`doc/BACKLOG.md`,
  item 2).
- **The web UI reads Robinhood's database and never changes it.**
  Running policies or deleting data from the UI is out of scope.

### Licences

- The Robinhood engine and its tools remain under **CeCILL-C**.
- The web UI and the Checkmk plugin are **GPL-2.0-or-later**.
- All dependencies are GPLv3-compatible.
