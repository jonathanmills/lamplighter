#!/bin/bash
# SPDX-License-Identifier: CECILL-C
# Copyright (C) 2026 Jonathan Mills
#
# Data for the side-by-side tests: the generated test tree in /data (the
# workbench's tmpfs, so it is regenerated after a restart) scanned by the
# C reference engine into its own database, robinhood_difftest. Both sides
# of every comparison then read the same database. Runs in the workbench.
#
# Usage: setup.sh REFERENCE_DIR

set -euo pipefail
ref=$1
here=$(cd "$(dirname "$0")" && pwd)
db=robinhood_difftest

# a fresh database every run (only this test database, never robinhood_dev)
mysql -h mariadb -u root -pdevroot -e \
    "DROP DATABASE IF EXISTS $db; CREATE DATABASE $db; GRANT ALL PRIVILEGES ON $db.* TO 'robinhood'@'%';" 2>/dev/null

if [[ -z $(ls -A /data 2>/dev/null) ]]; then
    echo "generating the test tree in /data"
    python3.12 /devenv/testdata/generate.py /data /devenv/ldap/data.ldif >/dev/null
fi

echo "scanning /data into $db with the reference engine"
LD_LIBRARY_PATH=$ref/src/modules/.libs \
    "$ref/src/robinhood/lamplighter" --scan --once --alter-db -f "$here/difftest.conf" >/dev/null 2>&1
LD_LIBRARY_PATH=$ref/src/modules/.libs \
    "$ref/src/robinhood/lamplighter" --run=alert --target=all --once -f "$here/difftest.conf" >/dev/null 2>&1 || true
n=$(mysql -h mariadb -u root -pdevroot -N "$db" -e "SELECT COUNT(*) FROM ENTRIES" 2>/dev/null)
echo "$db: $n entries"

# The users and groups the test suite's configurations name in owner and
# group conditions (its own setup creates testuser). With
# uid_gid_as_numbers, an unknown name fails closed in Rust while C uses an
# uninitialised id (doc/RUST-PLAN.md), so they must resolve to compare.
# The workbench is a throwaway container.
for name in testuser tutu babar foo; do
    getent group "$name" >/dev/null || groupadd "$name"
    getent passwd "$name" >/dev/null || useradd -M -N -g "$name" -s /sbin/nologin "$name"
done

# The policy includes the test suite builds for each PURPOSE
# (tests/test_suite/2-run-tests.sh), for loading its configurations with
# their policies (stage 2a.3 on)
env=/build/difftest-env
tpl=$here/../../doc/templates/includes
mkdir -p "$env"
sed -e "s/cleanup/purge/" "$tpl/tmpfs.inc" > "$env/policies-tmpfs.inc"
sed -e "s/lhsm_archive/migration/" -e "s/lhsm_release/purge/" -e "s/lhsm_remove/hsm_remove/" \
    "$tpl/lhsm.inc" > "$env/policies-lhsm.inc"
sed -e "s/backup_archive/migration/" -e "s/backup_remove/hsm_remove/" "$tpl/backup.inc" > "$env/policies-backup.inc"
cat >> "$env/policies-backup.inc" <<'INC'
define_policy purge {
    scope { type != directory }
    status_manager = none;
    default_action = common.unlink;
    default_lru_sort_attr = none;
}
INC
sed -e "s/shook_archive/migration/" -e "s/shook_release/purge/" -e "s/shook_remove/hsm_remove/" \
    "$tpl/shook.inc" > "$env/policies-shook.inc"

# Stage 2b: throwaway databases with schema defects, for the schema checks
bash "$here/schema_cases.sh"

# Stage 5a: the list manager's writes (wrtest) go to their own database,
# with the difftest schema and variables and no entries (each case clears
# the entry tables first). One configuration per commit_behavior, and
# one with debug messages.
wdb=robinhood_difftest_write
mysql -h mariadb -u root -pdevroot -e \
    "DROP DATABASE IF EXISTS $wdb; CREATE DATABASE $wdb; GRANT ALL PRIVILEGES ON $wdb.* TO 'robinhood'@'%';" 2>/dev/null
mysqldump -h mariadb -u root -pdevroot --no-data --routines --triggers "$db" 2>/dev/null | mysql -h mariadb -u root -pdevroot "$wdb" 2>/dev/null
mysqldump -h mariadb -u root -pdevroot --no-create-info "$db" VARS 2>/dev/null | mysql -h mariadb -u root -pdevroot "$wdb" 2>/dev/null
mkdir -p "$env/write"
for cb in transaction autocommit "periodic(3)"; do
    name=${cb%%(*}
    sed -e "s|db = $db;|db = $wdb;|" -e "s|^ListManager {|ListManager {\n    commit_behavior = $cb;|" \
        "$here/difftest.conf" > "$env/write/$name.conf"
done
# and with the debug messages
sed -e "s|debug_level = MAJOR;|debug_level = DEBUG;|" "$env/write/transaction.conf" > "$env/write/debug.conf"

# Stage 5b: files with and without an extended attribute, for the
# fileclass matching cases
mkdir -p "$env/xattr"
: > "$env/xattr/blue" && : > "$env/xattr/plain"
python3.12 -c 'import os, sys; os.setxattr(sys.argv[1], "user.color", b"blue")' "$env/xattr/blue"

# lux-report's activity, deferred removal and maintenance reports:
# a copy of the test database in other states (a scan running, a policy
# run in progress, usage checked, entries removed), which the maintenance
# cases also write to (stage 4).
rdb=robinhood_difftest_report
mysql -h mariadb -u root -pdevroot -e \
    "DROP DATABASE IF EXISTS $rdb; CREATE DATABASE $rdb; GRANT ALL PRIVILEGES ON $rdb.* TO 'robinhood'@'%';" 2>/dev/null
mysqldump -h mariadb -u root -pdevroot --routines --triggers "$db" 2>/dev/null | mysql -h mariadb -u root -pdevroot "$rdb" 2>/dev/null
mysql -h mariadb -u root -pdevroot "$rdb" 2>/dev/null <<'SQL'
REPLACE INTO VARS VALUES ('LastScanStatus','running'),('LastScanLastActionTime','1795999000'),
  ('LastScanCurMsPerEntry','0.25'),('PrevScanStartTime','1795000000'),('PrevScanEndTime','1795003725'),
  ('LastScanErrors','3'),('LastScanTimeouts','1'),('MaxUsage','87.25'),
  ('alert_start_current','1795990000'),('alert_trigger_current','scheduled run, target: all'),
  ('purge_start','1795900000'),('purge_trigger','usage > 85%'),('purge_status','12 successful actions'),
  ('NextMaintenance','1797000000');
INSERT INTO SOFT_RM (id,fullpath,uid,gid,size,blocks,last_access,last_mod,last_mdchange,type,mode,nlink,rm_time) VALUES
  ('84ABCC3:FFFF01','/data/home/alice/gone1.dat','alice','proj-astro',1234,8,1795000000,1795000000,1795000000,'file',420,1,1795500000),
  ('84ABCC3:FFFF02','/data/scratch/gone2','bob','proj-astro',0,0,1795100000,1795100000,1795100000,'dir',493,2,1795400000);
SQL
# 30 directories with distinct child counts (rank x 100 extra names, with no
# entries): the generated tree has many directories of 40 children, and
# the C top-dirs report returns ties in no stable order
mysql -h mariadb -u root -pdevroot "$rdb" 2>/dev/null <<'SQL'
INSERT INTO NAMES (id,pkn,parent_id,name,path_update)
WITH RECURSIVE seq AS (SELECT 1 n UNION ALL SELECT n+1 FROM seq WHERE n < 3000)
SELECT CONCAT('FAKE', d.rk, '_', s.n), SHA1(CONCAT(d.id, '/fake', s.n)), d.id, CONCAT('fake', s.n), 0
FROM (SELECT id, ROW_NUMBER() OVER (ORDER BY id) rk FROM ENTRIES WHERE type='dir') d
JOIN seq s ON s.n <= d.rk * 100 WHERE d.rk <= 30;
SQL
sed -e "s|db = $db;|db = $rdb;|" "$here/difftest.conf" > "$env/report.conf"

# a copy without SOFT_RM: a failed query of the removed entries (stage 4)
ndb=robinhood_difftest_nosoftrm
mysql -h mariadb -u root -pdevroot -e \
    "DROP DATABASE IF EXISTS $ndb; CREATE DATABASE $ndb; GRANT ALL PRIVILEGES ON $ndb.* TO 'robinhood'@'%';" 2>/dev/null
mysqldump -h mariadb -u root -pdevroot --routines --triggers "$rdb" 2>/dev/null | mysql -h mariadb -u root -pdevroot "$ndb" 2>/dev/null
mysql -h mariadb -u root -pdevroot "$ndb" -e "DROP TABLE SOFT_RM" 2>/dev/null
sed -e "s|db = $db;|db = $ndb;|" "$here/difftest.conf" > "$env/nosoftrm.conf"
