# nodekit: the Rust policy engine on a real Lustre test filesystem

Stage 6h of the move to Rust (`doc/RUST-POLICY-RUNS.md`). The kit compares
the Rust policy engine with the installed C engine on a test node's real
Lustre filesystem. **You run it by hand on the node. No agent runs anything
there.** Each phase prints what it will do and waits for you to type `yes`.
Each phase stops at its first unexpected result, writes a report, and exits
with status 2. It never retries.

## What it touches

| Phase | Reads | Writes |
|---|---|---|
| `check` | the configuration, the production database (a row count), the filesystem (`stat`) | its report; a tripwire self-test in the work directory |
| `dryrun` | the production database (`mysqldump --single-transaction`), the filesystem (the engines' `stat` calls) | two scratch databases, `<prefix>_dry_c` and `_dry_rust`; logs in the work directory |
| `sandbox` | the sandbox | `<fs>/<sandbox_name>` (it makes and removes only that directory); two scratch databases |
| `daemon` | the sandbox | the same as `sandbox` |
| `cleanup` | | drops the databases the kit made; removes the sandbox if the kit made it |

The kit never writes to the production database. It never issues an HSM
request: policies that use the `lhsm` or `backup` status managers or their
actions are left out and listed as `SKIP`, because the test filesystem has
no HSM. It never registers a changelog user.

**The guards, besides your `yes`:**
- **Tripwire.** Every engine run loads `lib/sqllog.so`. In `dryrun`, any
  call that would change anything below the filesystem's root (remove,
  rename, link, create, chmod, chown, utime, setxattr, truncate, open for
  writing) prints `TRIPWIRE` and aborts the engine. In `sandbox` and
  `daemon`, changes are let through only strictly below each side's tree
  (never the tree itself, never through `..`). `check` tests the tripwire
  first.
- **Scratch databases.** The kit writes only databases named
  `<scratch_prefix>_*` that it created itself; it records them in
  `<scratch_prefix>_meta`. It refuses the production database's name, and
  any existing database it did not make.
- **The sandbox.** The kit uses `<fs>/<sandbox_name>` only if the directory
  is absent or holds the kit's marker file (`.nodekit-sandbox`). The
  policies it generates are scoped to one side's tree. Each side's database
  is fresh, filled only by a partial scan of that tree.

## Build (on a build host, never on the node)

On an EL9 build host with `gcc`, `mariadb-devel`, `lustre-devel` (the node's
Lustre version) and Rust (`rust-toolset`), from a checkout of the branch to
test:

```sh
rust/nodekit/build.sh /tmp        # -> /tmp/lamplighter-nodekit-<git describe>.tar.gz
```

The build host must have the node's architecture and EL release.

## Run (on the test node, as root)

The node needs `python3.12`, the `mysql`/`mysqldump` clients, and a C
engine: the installed one, up to 1.3.4. From 1.4.0 the packages hold no C
engine; unpack the 1.3.4 package you built for the node into a directory
of its own (nothing is installed) and point the kit at it:

```sh
mkdir -p /var/tmp/lamplighter-c && cd /var/tmp/lamplighter-c
rpm2cpio /path/to/lamplighter-lustre-1.3.4-1.*.rpm | cpio -idm
# in nodekit.conf:
#   c_engine = /var/tmp/lamplighter-c/usr/sbin/lamplighter
#   c_libdir = /var/tmp/lamplighter-c/usr/lib64/lamplighter
```

```sh
tar xzf lamplighter-nodekit-*.tar.gz && cd lamplighter-nodekit-*
sha256sum -c SHA256SUMS
cp nodekit.conf.example nodekit.conf && vi nodekit.conf
```

`mysql_defaults` names a MariaDB option file for an account that can read
the production database and create the scratch ones. The engines connect
with the account in the site's configuration (`ListManager`), which needs
the same rights on the scratch databases. For example, as a MariaDB
administrator (replace the account and host with the configuration's):

```sql
GRANT ALL PRIVILEGES ON `lamplighter\_nodekit\_%`.* TO 'robinhood'@'localhost';
```

Then, one phase at a time, reading each report before going on:

```sh
./nodekit.py check
./nodekit.py dryrun
./nodekit.py sandbox
./nodekit.py daemon       # optional
./nodekit.py cleanup
```

## Reports

Each phase writes `<work_dir>/reports/<phase>-<time>/` and a `.tar.gz` of
it: `summary.txt` lists each comparison as one of:
- `PASS`: identical after normalization (times, durations, rates, ids);
- `EXPECT`: differs only as the C bug fixed in the Rust code says it
  should;
- `SKIP`: left out, with the reason;
- `DIFF`: the engines differ, and the phase stops there. Each difference
  is shown in a `diff-*.txt` file.

Before a report is written, site names are replaced with placeholders:
- the filesystem's path, `<fs>`; its fsname and MGS NIDs;
- host names, the database server and the database names;
- user and group names, `<user:…>` and `<group:…>`;
- each component of a path outside the sandbox, hashed. The hashes map
  back through `<work_dir>/scrub-map.txt`, which stays on the node.

**Read the report before you attach it to a GitHub issue**: use the "6h
node report" issue template.
