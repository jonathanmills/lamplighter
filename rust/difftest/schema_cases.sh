#!/bin/bash
# SPDX-License-Identifier: CECILL-C
# Copyright (C) 2026 Jonathan Mills
#
# Throwaway databases for the stage 2b schema checks (ListMgr_Init in
# report-only mode, CheckLastFS): each is a copy of robinhood_difftest's
# schema (tables, functions, VARS; no entries) with one defect, named
# robinhood_schema_<case>, and a configuration for it in
# /build/difftest-env/schema/<case>.conf. Only these test databases are
# created or changed. Runs in the workbench, from setup.sh.

set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
out=/build/difftest-env/schema
src_db=robinhood_difftest
sql() { mysql -h mariadb -u root -pdevroot "$@" 2>/dev/null; }

base=/build/difftest-env/schema-base
out2=/build/difftest-env/schema-init
rm -rf "$out" "$out2" "$base" && mkdir -p "$out" "$out2" "$base"
sql -N -e "SHOW DATABASES LIKE 'robinhood\_schema\_%'" | while read -r db; do sql -e "DROP DATABASE $db"; done
mysqldump -h mariadb -u root -pdevroot --no-data --routines --triggers "$src_db" > "$base/schema.sql" 2>/dev/null
mysqldump -h mariadb -u root -pdevroot --no-create-info "$src_db" VARS > "$base/vars.sql" 2>/dev/null
mysqldump -h mariadb -u root -pdevroot --routines --triggers "$src_db" > "$base/data.sql" 2>/dev/null

# case name, then the SQL that introduces its defect
cases=(
  "ok" ""
  "missing_col" "ALTER TABLE ENTRIES DROP COLUMN blocks"
  "missing_last" "ALTER TABLE ENTRIES DROP COLUMN alert_lstalrt"
  "extra_col" "ALTER TABLE ENTRIES ADD COLUMN foo INT"
  "extra_mid" "ALTER TABLE ENTRIES ADD COLUMN foo INT AFTER size"
  "shuffled" "ALTER TABLE ENTRIES MODIFY COLUMN blocks bigint(20) unsigned DEFAULT 0 AFTER uid"
  "old_name" "ALTER TABLE ENTRIES CHANGE uid owner varbinary(127) DEFAULT 'unknown'"
  "old_name_moved" "ALTER TABLE ENTRIES CHANGE uid owner varbinary(127) DEFAULT 'unknown' AFTER size"
  "wrong_type" "ALTER TABLE ENTRIES MODIFY size INT"
  "wrong_enum" "ALTER TABLE ENTRIES MODIFY alert_status enum('','x') DEFAULT ''"
  "no_main" "DROP TABLE ENTRIES"
  "no_acct" "DROP TABLE ACCT_STAT"
  "acct_pk" "ALTER TABLE ACCT_STAT DROP PRIMARY KEY, DROP COLUMN type"
  "acct_nocount" "ALTER TABLE ACCT_STAT DROP COLUMN count"
  "acct_nosz" "ALTER TABLE ACCT_STAT DROP COLUMN sz1K"
  "acct_extra" "ALTER TABLE ACCT_STAT ADD COLUMN foo INT"
  "acct_shuffled" "ALTER TABLE ACCT_STAT MODIFY COLUMN blocks bigint(20) unsigned DEFAULT 0 AFTER uid"
  "no_softrm" "DROP TABLE SOFT_RM"
  "softrm_fid" "ALTER TABLE SOFT_RM CHANGE id fid varbinary(64) NOT NULL"
  "softrm_extra" "ALTER TABLE SOFT_RM ADD COLUMN foo INT"
  "vars_extra" "ALTER TABLE VARS ADD COLUMN foo INT"
  "no_vars" "DROP TABLE VARS"
  "names_nopkn" "ALTER TABLE NAMES DROP PRIMARY KEY, DROP COLUMN pkn"
  "names_extra" "ALTER TABLE NAMES ADD COLUMN foo INT"
  "no_names" "DROP TABLE NAMES"
  "no_annex" "DROP TABLE ANNEX_INFO"
  "annex_extra" "ALTER TABLE ANNEX_INFO ADD COLUMN foo INT"
  "no_func" "DROP FUNCTION one_path"
  "func_version" "UPDATE VARS SET value='1.5' WHERE varname='VersionFunctionSet'"
  "no_func_version" "DELETE FROM VARS WHERE varname='VersionFunctionSet'"
  "fs_path_other" "UPDATE VARS SET value='/other' WHERE varname='FS_Path'"
  "rootid_other" "UPDATE VARS SET value='1/2' WHERE varname='RootId'"
  "empty" "DROP TABLE ENTRIES, NAMES, ANNEX_INFO, ACCT_STAT, SOFT_RM, VARS"
  "vars_write" ""
)
conf() {   # conf CASE DB [EXTRA GENERAL LINES]
    sed -e "s/db = robinhood_difftest;/db = $2;/" \
        -e "s|^    fs_type = tmpfs;|    fs_type = tmpfs;\n$3|" "$here/difftest.conf" > "$out/$1.conf"
}
mk() {   # mk DB SQL [KIND]: KIND schema (default), data (with entries), empty
    # (the recipe, for schema_reset.sh: a database ListMgr_Init changes is
    # made again before each side's run)
    mkdir -p "$base/db"
    { echo "${3:-schema}"; echo "$2"; } > "$base/db/$1"
    bash "$here/schema_reset.sh" --db "$1"
}
i=0
while (( i < ${#cases[@]} )); do
    name=${cases[i]} change=${cases[i+1]}
    mk "robinhood_schema_$name" "$change"
    conf "$name" "robinhood_schema_$name" ""
    i=$((i + 2))
done
# configurations that differ from the database (on an intact copy)
conf "cfg_numbers" robinhood_schema_ok "    uid_gid_as_numbers = yes;"
conf "cfg_fsid" robinhood_schema_ok "    fs_key = fsid;"
conf "cfg_devid" robinhood_schema_ok "    fs_key = devid;"
conf "cfg_wrong_type" robinhood_schema_ok "    check_mounted = no;"
sed -i 's/fs_type = tmpfs;/fs_type = ext4;/' "$out/cfg_wrong_type.conf"
conf "cfg_wrong_type_mounted" robinhood_schema_ok ""
sed -i 's/fs_type = tmpfs;/fs_type = ext4;/' "$out/cfg_wrong_type_mounted.conf"
conf "cfg_no_path" robinhood_schema_ok ""
sed -i 's|fs_path = /data;|fs_path = /data/no/such/dir;|' "$out/cfg_no_path.conf"
conf "cfg_root_fs" robinhood_schema_ok "    check_mounted = no;"
sed -i 's|fs_path = /data;|fs_path = /etc;|; s/fs_type = tmpfs;/fs_type = overlay;/' "$out/cfg_root_fs.conf"
conf "cfg_extra_policy" robinhood_schema_ok ""
cat >> "$out/cfg_extra_policy.conf" <<'CFG'
define_policy chk { scope = all; status_manager = checker; default_action = none; default_lru_sort_attr = none; }
define_policy mg { scope = all; status_manager = modeguard; default_action = none; default_lru_sort_attr = none; }
CFG
conf "cfg_no_policy" robinhood_schema_ok ""
sed -i 's|^%include "/src/doc/templates/includes/alerts.inc"||; /^alert_rules {/,$d' "$out/cfg_no_policy.conf"
conf "cfg_no_db" robinhood_schema_none ""
mk robinhood_schema_nothing "" empty
conf "cfg_nothing" robinhood_schema_nothing ""

# Stage 6i: ListMgr_Init as the daemon runs it (creating, and with
# --alter-db altering), on cases of their own (schema-init/), besides the
# ones above
conf2() {   # conf2 CASE DB [EXTRA LISTMANAGER LINES]
    sed -e "s/db = robinhood_difftest;/db = $2;/" \
        -e "s|^    MySQL {|$3\n    MySQL {|" "$here/difftest.conf" > "$out2/$1.conf"
}
mk2() {   # mk2 CASE SQL [KIND] [EXTRA LISTMANAGER LINES]
    mk "robinhood_schema_i_$1" "$2" "${3:-schema}"
    conf2 "$1" "robinhood_schema_i_$1" "${4:-}"
}
mk2 default_changed "ALTER TABLE ENTRIES ALTER COLUMN type SET DEFAULT 'dir'"
mk2 default_null "ALTER TABLE ENTRIES ALTER COLUMN size DROP DEFAULT; INSERT INTO ENTRIES (id, size) VALUES ('nullsize', NULL)"
mk2 two_missing "ALTER TABLE ENTRIES DROP COLUMN last_access, DROP COLUMN last_mod"
mk2 trig_version "UPDATE VARS SET value='1.5' WHERE varname='VersionTriggerSet'"
mk2 trig_missing "DROP TRIGGER ACCT_ENTRY_UPDATE"
mk2 acct_off "" schema "    accounting = no;"
mk2 data_no_acct "DROP TABLE ACCT_STAT" data
mk2 data_acct_pk "ALTER TABLE ACCT_STAT DROP PRIMARY KEY, DROP COLUMN type" data
mk2 data_extra "ALTER TABLE ENTRIES ADD COLUMN foo INT AFTER size, ADD COLUMN bar INT" data
echo "schema cases: $(ls "$out"/*.conf | wc -l) configurations, $(ls "$out2"/*.conf | wc -l) for the daemon's init"
