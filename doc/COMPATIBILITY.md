# Lamplighter's compatibility promise with Robinhood

*Status: agreed design, November 2026, implemented by the rename (commits 0555c0a9, 41ddfa5a and 8914f537). This document is the contract all later work must keep.*

Lamplighter is a fork of the [Robinhood Policy Engine](https://github.com/cea-hpc/robinhood) by CEA. As a firm project goal, out of respect for Robinhood and to make trying Lamplighter safe, **a site running Robinhood can move to Lamplighter, or back, without converting anything.**

**Who the promise covers.** It is a qualified promise, for the sites Lamplighter is built for: **Robinhood 3.2.0 with a MySQL or MariaDB database.** Such a site can run Lamplighter on the same terms (the same database, configuration and data). Other installations are outside it, in particular Robinhood with SQLite, which Lamplighter does not support (it does not scale to the target sites; such a site first moves its database to MariaDB), and Robinhood versions other than 3.2.0.

## 1. The database: unchanged

- **No changes to Robinhood's database schema or its data structures.** Lamplighter uses Robinhood 3.2's tables, columns, triggers, stored functions and `VARS` entries exactly as they are.
- Robinhood adapts its schema to the configuration: enabling a policy, for example, adds that policy's status columns. Lamplighter keeps that behavior exactly, so **the same configuration produces the same schema**, in either program. This is true of policies made in the Policy Editor too: a checksum policy's columns are the ones Robinhood's own `--alter-db` adds for the same policy written by hand, and the editor writes such a policy only once they exist or an operator has staged the change for a maintenance window.
- The web UI keeps its own data (collector results and the audit copy) in a **separate schema** (`lamplighter_webui`). It never writes Robinhood's tables, and Robinhood is unaffected by its presence.
- **Optional indexes, on a read replica.** `lamplighter-config replica_indexes create <db>` adds secondary indexes to `ENTRIES` (owner, group and size) and `NAMES` (id, parent_id) for the web UI's whole-filesystem search and its collector. They add no tables, columns or data, Robinhood ignores them, and `replica_indexes drop` removes them. The command refuses a server that is not a replica: there, add `--force-primary` deliberately (a single-server installation), knowing that each index costs disk space and slows Robinhood's database writes.
- Database names belong to the site (for example `robinhood_lustre`) and are never renamed.
- **The Policy Editor** (optional, off by default) also keeps its policies in `lamplighter_webui`, and writes each one as an ordinary Robinhood configuration file in `/var/lib/lamplighter/policies.d/`, pulled in by one line a site adds to its configuration (`%include "/var/lib/lamplighter/policies.d/index.conf"`). It never edits a hand-written file. The generated files use only Robinhood 3.2's syntax and modules; a policy whose type has a status manager would add that policy's status columns, as the same policy written by hand would (report, purge and rmdir have none; checksum and archive have one (archive shares Robinhood's `lhsm` columns with the site's own HSM policies), and the editor writes it only once its columns exist or an operator has staged the change for a maintenance window: Robinhood's own `--alter-db` adds the columns, exactly as for a hand-written checksum policy). Removing the `%include` line returns the configuration to exactly what the site wrote.

## 2. Configuration files: same contents, Lamplighter's directory

- Lamplighter reads its configuration only from **`/etc/lamplighter.d/`**. It does **not** read `/etc/robinhood.d/`.
- A Robinhood configuration file, for example `/etc/robinhood.d/my-lustre-fs.conf`, **works unchanged when copied** to `/etc/lamplighter.d/my-lustre-fs.conf`:
  - The configuration syntax, block names, parameters, module names (`lhsm.archive`, `common.unlink`, …) and policy definitions are identical.
  - Lamplighter ships the standard include files under the **same names** in `/etc/lamplighter.d/includes/`, so lines like `%include "includes/tmpfs.inc"` resolve. A site's *own* include files are copied along with the configuration.
  - Absolute paths inside a file, such as `password_file` and `log_file`, work as written, as long as those files exist. Updating them is optional.

### Commands named in configuration files

Policy actions can run external programs, for example `cmd("/usr/sbin/rbh_cksum.sh '{output}' '{path}'")`. Some of those programs are helpers that Robinhood ships and Lamplighter renames. Lamplighter handles them as follows:

1. **Only an exact list of names Lamplighter itself renamed** is recognised: the `rbh-*` commands, `rbh_cksum.sh`, `rbhext_tool` and similar shipped helpers. There is no pattern matching.
2. **Only the program at the start of a `cmd(...)` command line** is considered. Nothing else is ever rewritten: not other text in the command, not file paths, database names or `$VARIABLES`, and nothing outside `cmd(...)`.
3. **If the old name is not installed,** the program name is translated to the new one, and a **warning** is logged whenever the configuration is loaded, quoting the parameter and the command, the old and new names, and how to update the file.
4. **If `lamplighter-compat` is installed** (which provides the old names), nothing is translated. The warning is still logged, so admins see exactly what runs.
5. **`lamplighter-config check FILE`** reports every occurrence with its file and line (including files the configuration `%include`s), and `lamplighter-config check --fix FILE` writes `FILE.lamplighter` copies to review. It never edits a configuration in place.

These strings are commands that run on production data, sometimes deleting it, so the rules are deliberately narrow and always visible.

## 3. Commands, daemon and packages

**The naming rule follows Unix's `bin`/`sbin` split.** The read-only query tools, installed in `/usr/bin` (man section 1), carry the `lux-` prefix (Latin for *light*): `lux-find`, `lux-du` and `lux-report`. Everything else carries the project's name, `lamplighter`: the daemon, the administration tools in `/usr/sbin` (documented in man section 8), helpers, services, users, paths, packages, schemas and environment variables.

| Robinhood | Lamplighter |
|---|---|
| `rbh-find`, `rbh-du` (`/usr/bin`) | `lux-find`, `lux-du` |
| `rbh-report` (`/usr/sbin`) | `lux-report` (`/usr/bin`; `lamplighter-report` in `/usr/sbin` until 1.3.0, which stays as a link to it) |
| `rbh-diff`, `rbh-undelete`, `rbh-rebind` (`/usr/sbin`) | `lamplighter-diff`, `lamplighter-undelete`, `lamplighter-rebind` |
| `rbh-config` | `lamplighter-config` |
| daemon `robinhood` | daemon `lamplighter` |
| `robinhood@<fs>.service`, `/etc/sysconfig/robinhood.<fs>` | `lamplighter@<fs>.service`, `/etc/sysconfig/lamplighter.<fs>` |
| `/etc/robinhood.d/` | `/etc/lamplighter.d/` |
| RPMs `robinhood`, `robinhood-adm`, `robinhood-lustre`/`-posix`, … | `lamplighter`, `lamplighter-adm`, `lamplighter-lustre`/`-posix`, …, with `Obsoletes`/`Provides` so an upgrade replaces Robinhood cleanly |

- **`lamplighter-compat`** is an optional package for sites with existing scripts and cron jobs. It provides the old names as links: `rbh-find`/`rbh-du`/`rbh-report` → `lux-find`/`lux-du`/`lux-report` (`rbh-report` stays in `/usr/sbin`), the other `rbh-*` → `lamplighter-*`, `robinhood` → `lamplighter`, and the renamed helpers (`rbh_cksum.sh` → `lamplighter-cksum.sh`, `rbhext_tool*` → `lamplighter-ext-tool*`).
- **Internal source identifiers stay** (`rbh_*` functions, `RBH_*` macros, module library names). Users never see them, and keeping them makes merging CEA's future fixes easy.

## 4. Trying Lamplighter on a copy of a Robinhood database

1. `mysqldump` the Robinhood database, and restore it on a test node. The node must be a Lustre client configured like the production one, with the same filesystem mounted.
2. Install Lamplighter, copy the configuration file into `/etc/lamplighter.d/`, and point it at the restored database.
3. Use the read-only tools and the web UI: `lux-report`, `lux-find`, `lux-du`.

**Warning: the test node shares the production filesystem.**
- **Never read the MDT changelog with the production reader ID** (usually `cl1`). Reading clears records, which takes them away from the production Robinhood. Run scan-free and read-only, or register a separate changelog reader for the test.
- **Never run real policies.** A purge on the test node deletes *real files* on the shared filesystem. Use dry-run modes only.

Going back is equally simple: the database and configuration files were never converted.
