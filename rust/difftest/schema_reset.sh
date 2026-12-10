#!/bin/bash
# SPDX-License-Identifier: CECILL-C
# Copyright (C) 2026 Jonathan Mills
#
# Make a schema case's database again (schema_cases.sh): before each side's
# run of a case that changes it (ListMgr_Init creating or altering the
# schema, stage 6i), so that both start from the same state. The recipe is
# /build/difftest-env/schema-base/db/<database>: its kind (schema: the
# difftest schema and VARS, no entries; data: the difftest database with
# its entries; lustre: the Lustre test database's schema and VARS, from
# schema_cases_lustre.sh; empty), then the SQL that introduces the case's
# defect.
#
# Usage: schema_reset.sh CONF | --db DATABASE   (a database without a
# recipe is left alone)

set -euo pipefail
base=/build/difftest-env/schema-base
sql() { mysql -h mariadb -u root -pdevroot "$@" 2>/dev/null; }
if [[ $1 == --db ]]; then
    db=$2
else
    db=$(sed -n 's/^ *db = \(.*\);/\1/p' "$1" | head -1)
fi
recipe=$base/db/$db
[[ -f $recipe ]] || exit 0
kind=$(head -1 "$recipe")
change=$(tail -n +2 "$recipe")
sql -e "DROP DATABASE IF EXISTS $db; CREATE DATABASE $db; GRANT ALL PRIVILEGES ON $db.* TO 'robinhood'@'%'"
case $kind in
schema) sql "$db" < "$base/schema.sql"; sql "$db" < "$base/vars.sql" ;;
data) sql "$db" < "$base/data.sql" ;;
lustre) sql "$db" < "$base/lustre-schema.sql"; sql "$db" < "$base/lustre-vars.sql" ;;
empty) ;;
esac
[[ -z $change ]] || sql "$db" -e "$change"
