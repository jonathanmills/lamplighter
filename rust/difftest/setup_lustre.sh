#!/bin/bash
# SPDX-License-Identifier: CECILL-C
# Copyright (C) 2026 Jonathan Mills
#
# The Lustre test database, robinhood_difftest_lustre, for the Lustre
# flavour of the side-by-side tests (doc/RUST-PLAN.md). There is no Lustre
# filesystem to scan, so:
#   1. the Lustre build of the C list manager creates the schema
#      (dbtest @lmgrcreate: the Lustre column types and stripe tables are
#      C's own);
#   2. the entries of the POSIX test database are copied in, each id
#      rewritten as a FID (0x200000400:0x<inode>:0x0, the form a Lustre
#      build stores);
#   3. stripe layouts, OST pools and project ids are made up, from a
#      checksum of each id, so every run makes the same database.
# Both sides of every comparison then read it. Runs in the workbench,
# after setup.sh, build_lustre.sh and the Lustre reference.
#
# Usage: setup_lustre.sh LUSTRE_REFERENCE_DIR DBTEST
#   e.g. setup_lustre.sh /build/reference/v1.0.0-lustre /build/difftest-c-lustre/dbtest

set -euo pipefail
ref=$1
dbtest=$2
here=$(cd "$(dirname "$0")" && pwd)
src=robinhood_difftest
db=robinhood_difftest_lustre
env=/build/difftest-env/lustre
# (only the password warning is hidden)
sql() { mysql -h mariadb -u root -pdevroot "$@" 2> >(grep -v "Using a password" >&2); }

mkdir -p "$env"
sed -e "s|fs_type = tmpfs;|fs_type = lustre;|" -e "s|db = $src;|db = $db;|" "$here/difftest.conf" > "$env/difftest-lustre.conf"

sql -e "DROP DATABASE IF EXISTS $db; CREATE DATABASE $db; GRANT ALL PRIVILEGES ON $db.* TO 'robinhood'@'%';"
(cd /tmp && LD_LIBRARY_PATH=$ref/src/modules/.libs "$dbtest" "$env/difftest-lustre.conf" @lmgrcreate >/dev/null 2>&1)

# POSIX ids are "<fs_key>:<inode>" in hexadecimal; FIDs print in lower
# case (LOWER() leaves binary strings alone: convert first)
lower() { echo "LOWER(CONVERT($1 USING latin1))"; }
fid() { echo "CONCAT('0x200000400:0x', $(lower "SUBSTRING_INDEX($1, ':', -1)"), ':0x0')"; }
cols() { sql -N -e "SELECT GROUP_CONCAT(COLUMN_NAME ORDER BY ORDINAL_POSITION) FROM information_schema.COLUMNS
                    WHERE TABLE_SCHEMA='$src' AND TABLE_NAME='$1' AND COLUMN_NAME NOT IN ($2)"; }
c=$(cols ENTRIES "'id'")
# (C's triggers fill ACCT_STAT as the entries go in)
sql "$db" -e "INSERT INTO ENTRIES (id,$c) SELECT $(fid id),$c FROM $src.ENTRIES"
sql "$db" -e "INSERT INTO NAMES (id,parent_id,name,path_update,pkn)
              SELECT $(fid id),$(fid parent_id),name,path_update,sha1(CONCAT($(fid parent_id),'/',name)) FROM $src.NAMES"
sql "$db" -e "INSERT INTO ANNEX_INFO (id,link) SELECT $(fid id),link FROM $src.ANNEX_INFO"
sql "$db" -e "DELETE FROM VARS; INSERT INTO VARS SELECT * FROM $src.VARS;
              UPDATE VARS SET value=CONCAT('0x200000400:0x', $(lower "SUBSTRING_INDEX(value, '/', -1)"), ':0x0')
              WHERE varname='RootId'"

# project ids: 0, 1000, 2000 or 3000
sql "$db" -e "UPDATE ENTRIES SET projid=(CRC32(id) % 4) * 1000"

# stripes of files: 1 to 4 stripes of 1 or 4 MiB on OSTs 0-15, in no pool or
# pool 'flash' or 'archive'; one file in ten has no stripe information.
# details: the 20 bytes after ost_idx in C's stripe_item_t (ost_gen,
# obj_id, obj_seq), little-endian.
sql -N "$db" -e "SELECT id, CRC32(id) FROM ENTRIES WHERE type='file'" | python3.12 -c '
import sys, struct
info, items = [], []
for line in sys.stdin:
    pk, crc = line.split("\t"); crc = int(crc)
    if crc % 10 == 0:
        continue
    count = 1 + crc % 4
    size = (1 << 20) * (4 if crc % 2 else 1)
    pool = ["", "flash", "archive"][crc % 3]
    info.append("(%r,0,%d,%d,%r)" % (pk, count, size, pool))
    for i in range(count):
        det = struct.pack("<IQQ", 0, 0x1000 + crc % 100000 + i, 0)
        items.append("(%r,%d,%d,X%r)" % (pk, i, (crc + 7 * i) % 16, det.hex()))
def emit(table, rows):
    for k in range(0, len(rows), 1000):
        print("INSERT INTO %s VALUES %s;" % (table, ",".join(rows[k:k + 1000])))
emit("STRIPE_INFO", info)
emit("STRIPE_ITEMS", items)
' | sql "$db"

n=$(sql -N "$db" -e "SELECT COUNT(*) FROM ENTRIES")
s=$(sql -N "$db" -e "SELECT COUNT(*) FROM STRIPE_INFO")
echo "$db: $n entries, $s with stripe information"

# Schema defects of the stripe tables (the report-only checks of Lustre
# builds): copies of the schema (no entries) with one defect each.
dump=$(mktemp)
mysqldump -h mariadb -u root -pdevroot --no-data --routines --triggers "$db" 2>/dev/null > "$dump"
mysqldump -h mariadb -u root -pdevroot --no-create-info "$db" VARS 2>/dev/null >> "$dump"
while IFS='|' read -r name alter; do
    d=robinhood_schema_lustre_$name
    sql -e "DROP DATABASE IF EXISTS $d; CREATE DATABASE $d; GRANT ALL PRIVILEGES ON $d.* TO 'robinhood'@'%';"
    sql "$d" < "$dump"
    [[ -n $alter ]] && sql "$d" -e "$alter"
    sed -e "s|db = $db;|db = $d;|" "$env/difftest-lustre.conf" > "$env/schema-$name.conf"
done <<'CASES'
ok|
no_stripe_info|DROP TABLE STRIPE_INFO
no_stripe_items|DROP TABLE STRIPE_ITEMS
validator_type|ALTER TABLE STRIPE_INFO MODIFY validator VARCHAR(10)
validator_renamed|ALTER TABLE STRIPE_INFO CHANGE validator layout_gen INT
stripe_info_extra|ALTER TABLE STRIPE_INFO ADD COLUMN extra INT
stripe_items_missing|ALTER TABLE STRIPE_ITEMS DROP COLUMN details
stripe_items_order|ALTER TABLE STRIPE_ITEMS MODIFY ostidx INT UNSIGNED FIRST
CASES
rm -f "$dump"
echo "Lustre schema cases: $(ls "$env"/schema-*.conf | wc -l)"
