# Lamplighter in Rust

Lamplighter is written in Rust since 1.4.0: Robinhood's C engine was
translated stage by stage, from the outside in, each stage compared side
by side with the C code before it replaced it. The plan, rules and stages
are in [`doc/RUST-PLAN.md`](../doc/RUST-PLAN.md); the C sources left the
tree, and the references build from tags.

## Layout

| Path | What |
|---|---|
| `Cargo.toml`, `Cargo.lock` | The workspace. The lock file is committed, and builds use `--locked`. |
| `crates/lamplighter-common` | Shared pieces: build information and the `--version` banner (identical to the C tools'), and user and group names through NSS |
| `crates/lamplighter-config` | The configuration parser: Robinhood's syntax, with the C parser's trees, line numbers and error messages (a flex emulation and Bison's tables; see doc/RUST-PLAN.md, Stage 1). Then the configuration modules every tool loads (`modules.rs`, `load.rs`), the engine modules' status managers and actions as built-in tables (`smi.rs`), boolean expressions and fileclass sets (`boolexpr.rs`), the policies module: definitions, fileclasses and rules (`policies.rs`), and the status managers' own configuration blocks (`smcfg.rs`) |
| `crates/lamplighter-listmgr` | The list manager the read-only tools need (stage 2b), on libmariadb through a small binding (`mysql.rs`): connections (`mysql.rs`, `lmgr.rs`), the filesystem identity (`fsinfo.rs`), the report-only schema checks (`init.rs`, `schema.rs`), filters and their SQL (`filter.rs`), reports (`report.rs`), entries and the directory walk (`get.rs`), and in-memory matching (`matching.rs`) |
| `crates/lamplighter-tools` | What the command-line tools share (Robinhood's `cmd_helpers.c`): the configuration search, glibc getopt, status arguments, `-exec` placeholders and command spawning (through GLib, as C), and the report display (`display.rs`) |
| `crates/lux-find` | `lux-find`, translated from `rbh_find.c` and `rbh_find_printf.c` (stage 3): it replaces the C binary |
| `crates/lux-report` | `lux-report` (`lamplighter-report` until 1.3.0), translated from `rbh_report.c` (stage 4): it replaces the C binary, installed in `/usr/bin` |
| `crates/lux-du` | `lux-du`, translated from `rbh_du.c` (stage 2): it replaces the C binary, installed in `/usr/bin` by `Makefile.am` |
| `crates/lamplighter-engine` | The engine (stages 5 to 7): the scanner, the changelog reader, the entry pipeline, the policy runs and their actions, the status managers, the daemon (`src/bin/lamplighter`), `lamplighter-diff`, `lamplighter-undelete`, `lamplighter-rebind` and `lhsmtool_cmd` (with Lustre/HSM), installed in `/usr/sbin` |
| `Makefile.am` | Builds the workspace from the engine's `make`, with what `configure` decided. `make dist` bundles the crates (`cargo vendor`), so builds from a tarball or SRPM work offline. |
| `tools/check_licences.py` | Fails on any crate whose licence is not on the allowlist (run by `make check`) |
| `tools/gen_parser_tables.py` | Copies Bison's parse tables from the C grammar's `conf_yacc.c` (the reference's: the C sources left the tree in 1.4.0) into `lamplighter-config/src/tables.rs`; `--check` verifies the copy |
| `difftest/` | The side-by-side tests: the C references (`v1.0.0` for the tools, `v1.2.0` for the engine) against the candidates, on the same data |
| `nodekit/` | The test-node kit (stage 6h): the Rust policy engine against the C engine on a real Lustre test filesystem, run by hand phase by phase (`README.md` there); `devenv.sh nodekit-test` runs it on the fake Lustre |

## Building and testing

`make` builds the workspace, with what `configure` decided:

```
./autogen.sh && ./configure && make && make check
```

RHEL / Rocky 9 provide the toolchain as `rust-toolset`.

In the development environment, one command runs the cargo tests, the
licence check and every side-by-side case:

```
webui/devenv/devenv.sh rust-test
```

## The side-by-side tests

`difftest/run.sh` takes four steps:
1. Builds the C references, cached in `/build/reference/<tag>`, with a
   fixed `SOURCE_DATE_EPOCH`: `v1.0.0` for the configuration and the
   tools (stages 1 to 4), `v1.2.0` for the engine (stage 5: wrtest and the
   scans). `REFERENCE_TAG` and `ENGINE_REFERENCE_TAG` override them.
2. Scans the generated test tree into its own database,
   `robinhood_difftest`. The web UI's dev data is never touched.
3. Builds the Rust candidates with the reference's version and build date.
4. Runs every case in `difftest/cases/*.toml`.

It then does the same for the Lustre builds (`difftest/cases-lustre/`,
skipped with `LUSTRE_TESTS=no`): Lustre's user space built from source
(`build_lustre.sh`), the C reference built against it, a Lustre test
database (`setup_lustre.sh`), and `c/fakelustre.c` standing in for a
mounted Lustre (see `doc/RUST-PLAN.md`, stage 3L).

A case gives a reference command and a candidate command, or one per
file (`files = [...]`). The harness
compares their exit code and output, and optionally their standard
error. Log timestamps and process IDs are normalized; output with no
defined order can be compared sorted.

For the configuration parser, `c/cfgdump.c` prints what the C parser
built, and `fuzz_config.py` compares the two parsers on randomly
mutated configurations (`FUZZ_ITERATIONS`, `FUZZ_SEED`). A mismatch is
saved in `/build/fuzz-failures`.

For the configuration modules, `c/cfgload.c` runs the reference's C
modules as `rbh_cfg_load()` does and prints the settings they produced.
It includes the reference's `policy_loader.c` to reach its static
readers, and links jemalloc, as the tools do, so it can dlopen the
reference's engine modules. For the list manager, `c/dbtest.c` loads a configuration with the
reference's `rbh_cfg_load()`, connects with its `db_connect()` and runs
the queries given on the command line; the Rust example `dbtest` does the
same. A case with `sql = true` also compares the SQL each side sends:
`c/sqllog.c` is preloaded on libmariadb and logs every `mysql_real_query`.
For the list manager's writes (stage 5a), `c/wrtest.c` runs a sequence
of inserts, updates, batches, removals and commits given on the command
line with the reference list manager, and the Rust example `wrtest` runs
it with the Rust one, on the write test database `setup.sh` makes
(`robinhood_difftest_write`, one configuration per `commit_behavior`,
and one with debug messages). Removals by filter and soft removals take
their conditions in a small syntax described in `c/wrtest.c`; the names
of the temporary tables they create are normalized.
Each prints its return codes and dumps the tables it leaves; the cases
share their operations through `args`.

Scans (stage 5b) are compared by their result, since threads make the
order of SQL statements vary: `scantest.py` runs the cases in
`scan-cases/`, where the reference and the candidate scan the same tree in
lockstep, each into its own database (`robinhood_scan_ref`,
`robinhood_scan_cand`), and compares every table (rows sorted) and the
logs (sorted) after each step, with the clock fixed. Only timing (and
where an overlong log line is cut) is normalized. A case can build a tree
of its own in `/build/scantree`, change it between scans, and change the
configuration (`replace`); `--cand ref` runs the reference against itself.
A step can send a signal during the scan (`signal`, `after`): it then runs
on the real clock, and only the exit code, the log lines `keep` selects
and the variables `vars` names are compared. The reference's exit code
must be the expected one (`rc`), so that both sides failing alike on a
broken setup is not a pass.
The candidate is the Rust engine (`crates/lamplighter-engine`), driven by
its test-only example `lamplighter`, which nothing installs.

`schema_cases.sh` (run by `setup.sh`) builds throwaway databases for the
schema checks: copies of the difftest schema (tables, functions, `VARS`)
named `robinhood_schema_<case>`, each with one defect (a missing, extra,
shuffled, renamed or retyped column, a missing table or function, a wrong
version or root id), and configurations for them, also with differences
from the database (other policies, numeric uids, fs_key, filesystem type).

A case can set environment variables
(`env`): the test suite's configurations load with the policy includes
the test suite builds (`/build/difftest-env`, written by `setup.sh`).

A Rust tool replaces its C counterpart only when its cases are
identical.
