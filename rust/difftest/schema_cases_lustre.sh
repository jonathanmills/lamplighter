#!/bin/bash
# SPDX-License-Identifier: CECILL-C
# Copyright (C) 2026 Jonathan Mills
#
# Schema cases for the Lustre build's ListMgr_Init (stage 6i): databases
# made from the Lustre test database's schema (setup_lustre.sh: C's own
# Lustre schema, stripe tables included), each with one change, and their
# configurations in /build/difftest-env/schema-lustre/<case>.conf; each is
# made again before each side's run (schema_reset.sh). Runs in the
# workbench, after setup_lustre.sh.

set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
base=/build/difftest-env/schema-base
out=/build/difftest-env/schema-lustre
src_db=robinhood_difftest_lustre
sql() { mysql -h mariadb -u root -pdevroot "$@" 2>/dev/null; }

rm -rf "$out" && mkdir -p "$out" "$base/db"
mysqldump -h mariadb -u root -pdevroot --no-data --routines --triggers "$src_db" > "$base/lustre-schema.sql" 2>/dev/null
mysqldump -h mariadb -u root -pdevroot --no-create-info "$src_db" VARS > "$base/lustre-vars.sql" 2>/dev/null
mk() {   # mk CASE KIND SQL [CONFIGURATION ADDITION]
    local db=robinhood_schema_l_$1
    { echo "$2"; echo "$3"; } > "$base/db/$db"
    bash "$here/schema_reset.sh" --db "$db"
    sed -e "s|db = robinhood_difftest_lustre;|db = $db;|" /build/difftest-env/lustre/difftest-lustre.conf > "$out/$1.conf"
    [[ -z ${4:-} ]] || printf '%s\n' "$4" >> "$out/$1.conf"
}
lhsm='%include "/src/doc/templates/includes/lhsm.inc"'
mk ok lustre ""
mk empty empty ""
mk empty_lhsm empty "" "$lhsm"
mk add_lhsm lustre "" "$lhsm"
mk no_stripe_items lustre "DROP TABLE STRIPE_ITEMS"
mk validator_old lustre "ALTER TABLE STRIPE_INFO MODIFY validator VARBINARY(64)"
echo "Lustre schema cases: $(ls "$out"/*.conf | wc -l) configurations"
