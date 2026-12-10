#!/bin/bash
# SPDX-License-Identifier: CECILL-C
# Copyright (C) 2026 Jonathan Mills
#
# Run the side-by-side tests in the dev workbench (devenv.sh rust-test):
#   1. build the C references (cached) and test data: v1.0.0 for the
#      configuration and the tools (stages 1 to 4: their C sources left the
#      tree after v1.0.0), v1.2.0 for the engine (stage 5: the list
#      manager's writes, the scan and the pipeline, which v1.2.0 fixed on
#      Lustre; doc/RUST-PLAN.md, decided 2026-12-07)
#   2. build the Rust workspace's binaries and examples with the reference's
#      build information (version, release, the same fixed build date)
#   3. compare reference and candidate for every case in cases/*.toml
#   4. the same for the Lustre builds, cases-lustre/*.toml (build_lustre.sh,
#      setup_lustre.sh, c/fakelustre.c)
# Expects the current engine built in /build/lamplighter (devenv.sh build).

set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
tag=${REFERENCE_TAG:-v1.0.0}
etag=${ENGINE_REFERENCE_TAG:-v1.2.0}
export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-1795824000}
ref=/build/reference/$tag
eref=/build/reference/$etag
cur=/build/lamplighter
target=/build/difftest-target

bash "$here/build_reference.sh" "$tag"
bash "$here/build_reference.sh" "$etag"
bash "$here/setup.sh" "$ref"

# The C cfgdump: Robinhood's parser from the reference, printing its trees
mkdir -p /build/difftest-c
gcc -O1 -Wall -I"$ref/src/include" -I"$ref/src/cfg_parsing" $(pkg-config --cflags glib-2.0) \
    -o /build/difftest-c/cfgdump "$here/c/cfgdump.c" \
    "$ref/src/cfg_parsing/.libs/libconfigparsing.a" $(pkg-config --libs glib-2.0)
# The C cfgload: the reference configuration modules, linked as the tools are
# (jemalloc too: the engine modules it dlopens need it loaded at start)
r=$ref/src
gcc -O1 -Wall -DHAVE_CONFIG_H -D_MYSQL -D_MYSQL5 -I/usr/include/mysql -I"$r/include" -I"$r/list_mgr" \
    -I"$r/cfg_parsing" -I"$r/entry_processor" -DPOLICY_LOADER_C="\"$r/policies/policy_loader.c\"" $(pkg-config --cflags glib-2.0) \
    -o /build/difftest-c/cfgload "$here/c/cfgload.c" \
    -Wl,--start-group "$r/cfg_parsing/.libs/librbhcfg.a" "$r/fs_scan/.libs/libfsscan.a" \
    "$r/entry_processor/.libs/libentryproc.a" "$r/policies/.libs/libpolicies.a" \
    "$r/robinhood/.libs/librbhhelpers.a" "$r/list_mgr/.libs/liblistmgr.a" "$r/common/.libs/libcommontools.a" \
    "$r/cfg_parsing/.libs/libconfigparsing.a" -Wl,--end-group \
    $(pkg-config --libs glib-2.0 gmodule-2.0 gthread-2.0) -lmariadb -lz -lpthread -ldl -lm -ljemalloc
# Stage 2b: dbtest (configuration, connection, queries through the
# reference list manager) and the SQL-logging shim on libmariadb
gcc -O1 -Wall -DHAVE_CONFIG_H -D_MYSQL -D_MYSQL5 -I/usr/include/mysql -I"$r/include" -I"$r/list_mgr" \
    -I"$r/cfg_parsing" $(pkg-config --cflags glib-2.0) -o /build/difftest-c/dbtest "$here/c/dbtest.c" \
    -Wl,--start-group "$r/cfg_parsing/.libs/librbhcfg.a" "$r/fs_scan/.libs/libfsscan.a" \
    "$r/entry_processor/.libs/libentryproc.a" "$r/policies/.libs/libpolicies.a" \
    "$r/robinhood/.libs/librbhhelpers.a" "$r/list_mgr/.libs/liblistmgr.a" "$r/common/.libs/libcommontools.a" \
    "$r/cfg_parsing/.libs/libconfigparsing.a" -Wl,--end-group \
    $(pkg-config --libs glib-2.0 gmodule-2.0 gthread-2.0) -lmariadb -lz -lpthread -ldl -lm -ljemalloc
gcc -O1 -Wall -shared -fPIC -o /build/difftest-c/sqllog.so "$here/c/sqllog.c" -ldl
# Stage 5a: wrtest, the engine reference's list manager writes
r=$eref/src
gcc -O1 -Wall -DHAVE_CONFIG_H -D_MYSQL -D_MYSQL5 -I/usr/include/mysql -I"$r/include" -I"$r/list_mgr" \
    -I"$r/cfg_parsing" $(pkg-config --cflags glib-2.0) -o /build/difftest-c/wrtest "$here/c/wrtest.c" \
    -Wl,--start-group "$r/cfg_parsing/.libs/librbhcfg.a" "$r/fs_scan/.libs/libfsscan.a" \
    "$r/entry_processor/.libs/libentryproc.a" "$r/policies/.libs/libpolicies.a" \
    "$r/robinhood/.libs/librbhhelpers.a" "$r/list_mgr/.libs/liblistmgr.a" "$r/common/.libs/libcommontools.a" \
    "$r/cfg_parsing/.libs/libconfigparsing.a" -Wl,--end-group \
    $(pkg-config --libs glib-2.0 gmodule-2.0 gthread-2.0) -lmariadb -lz -lpthread -ldl -lm -ljemalloc

# Environment variables some configuration cases refer to ($VAR values and
# %include "$VAR"); both sides see the same environment.
export LL_TEST_VAR="value from the environment"
export LL_TEST_INCLUDE="$here/config-cases/inc/child.inc"
unset LL_TEST_UNDEFINED

# The Rust side, built with the reference's build information so banners
# and versions compare equal (configure's PACKAGE_VERSION and RELEASE).
version=$(sed -n 's/^PACKAGE_VERSION = //p' "$ref/Makefile")
release=$(sed -n 's/^RELEASE = //p' "$ref/Makefile")
echo "building the Rust candidates ($version-$release)"
(cd "$cur/rust" && \
 LAMPLIGHTER_VERSION="$version" LAMPLIGHTER_RELEASE="$release" \
 LAMPLIGHTER_BUILD_DATE="$(date --utc --date "@$SOURCE_DATE_EPOCH" '+%F %T')" \
 LAMPLIGHTER_LUSTRE_VERSION="" CARGO_TARGET_DIR="$target" \
 cargo build -q --release --locked --workspace --bins --examples)

src=$(cd "$here/../.." && pwd)
# Stage 1: the Rust parser's tables must be Bison's for the committed grammar
python3.12 "$src/rust/tools/gen_parser_tables.py" --check \
    "$ref/src/cfg_parsing/conf_yacc.c" "$src/rust/crates/lamplighter-config/src/tables.rs"

python3.12 "$here/difftest.py" --ref "$ref" --cur "$cur" --rust "$target/release" "$here"/cases/*.toml "$@"

# Stage 5b: scans compared by their result: the Rust engine (a test-only
# example) against the engine reference. SCAN_CANDIDATE=ref runs the reference
# against itself, which checks that the comparison is deterministic.
python3.12 "$here/scantest.py" --ref "$eref" --cand "${SCAN_CANDIDATE:-$target/release/lamplighter}" \
    "$here"/scan-cases/*.toml

# Stage 1: differential fuzzing of the configuration parser (mutants run
# next to the include files, so relative %include statements resolve)
(cd "$here/config-cases/inc" && python3.12 "$here/fuzz_config.py" \
    --cdump /build/difftest-c/cfgdump --rdump "$target/release/examples/cfgdump" \
    --iterations "${FUZZ_ITERATIONS:-10000}" --seed "${FUZZ_SEED:-1}" \
    "$here/config-cases/*.conf" "$src/doc/templates/**/*.conf" "$src/tests/**/*.conf")

# Stage 2a: the same for the configuration modules (values mutated too)
(cd "$here/config-cases/inc" && python3.12 "$here/fuzz_config.py" \
    --cdump /build/difftest-c/cfgload --rdump "$target/release/examples/cfgload" --args global,log,updt,lmgr \
    --iterations "${FUZZ_ITERATIONS:-10000}" --seed "${FUZZ_SEED:-1}" \
    "$here/config-cases/modules/*.conf" "$src/doc/templates/**/*.conf" "$src/tests/**/*.conf")

# Stage 5b: the daemon's EntryProcessor and FS_Scan modules
(cd "$here/config-cases/inc" && python3.12 "$here/fuzz_config.py" \
    --cdump /build/difftest-c/cfgload --rdump "$target/release/examples/cfgload" --args global,log,updt,lmgr,entryproc,fsscan \
    --iterations "${FUZZ_ITERATIONS:-10000}" --seed "${FUZZ_SEED:-1}" \
    "$here/config-cases/scan/*.conf" "$src/doc/templates/**/*.conf" "$src/tests/**/*.conf")

# Stages 2a.3 and 2a.4: the policies and status managers modules, on the
# test suite's configurations too (with the test suite's tmpfs policies)
(cd "$here/config-cases/inc" && \
 RBH_TEST_POLICIES=/build/difftest-env/policies-tmpfs.inc RH_ROOT=/tmp/mnt.rbh FS_TYPE=ext4 RH_DB=robinhood_test \
 RBH_TEST_LAST_ACCESS_ONLY_ATIME=no RBH_NUM_UIDGID=no LD_LIBRARY_PATH="$ref/src/modules/.libs" \
 python3.12 "$here/fuzz_config.py" \
    --cdump /build/difftest-c/cfgload --rdump "$target/release/examples/cfgload" --args global,log,updt,lmgr,policies,smi \
    --iterations "${FUZZ_ITERATIONS:-10000}" --seed "${FUZZ_SEED:-1}" \
    "$here/config-cases/defs/*.conf" "$here/config-cases/policies/*.conf" "$src/doc/templates/**/*.conf" "$src/tests/**/*.conf")

# Stage 6a: the policy run module (run parameters, schedulers, triggers)
(cd "$here/config-cases/inc" && \
 RBH_TEST_POLICIES=/build/difftest-env/policies-tmpfs.inc RH_ROOT=/tmp/mnt.rbh FS_TYPE=ext4 RH_DB=robinhood_test \
 RBH_TEST_LAST_ACCESS_ONLY_ATIME=no RBH_NUM_UIDGID=no LD_LIBRARY_PATH="$ref/src/modules/.libs" \
 python3.12 "$here/fuzz_config.py" \
    --cdump /build/difftest-c/cfgload --rdump "$target/release/examples/cfgload" --args global,log,updt,lmgr,policies,smi,runcfg \
    --iterations "${FUZZ_ITERATIONS:-10000}" --seed "${FUZZ_SEED:-1}" \
    "$here/config-cases/runcfg/*.conf" "$here/config-cases/runcfg-fixed/*.conf" "$src/doc/templates/**/*.conf" "$src/tests/**/*.conf")

# The Lustre flavour (cases-lustre/): the Lustre builds of the reference and
# of the Rust tools, on the Lustre test database, with c/fakelustre.so
# standing in for a mounted Lustre. LUSTRE_TESTS=no skips it.
if [[ ${LUSTRE_TESTS:-yes} == yes ]]; then
    bash "$here/build_lustre.sh"
    bash "$here/build_reference.sh" "$tag" lustre
    lref=/build/reference/$tag-lustre
    L=/build/lustre/root/usr
    lr=$lref/src
    mkdir -p /build/difftest-c-lustre
    gcc -O1 -Wall -DHAVE_CONFIG_H -D_MYSQL -D_MYSQL5 -I/usr/include/mysql -I"$L/include" -I"$lr/include" \
        -I"$lr/list_mgr" -I"$lr/cfg_parsing" $(pkg-config --cflags glib-2.0) \
        -o /build/difftest-c-lustre/dbtest "$here/c/dbtest.c" \
        -Wl,--start-group "$lr/cfg_parsing/.libs/librbhcfg.a" "$lr/fs_scan/.libs/libfsscan.a" \
        "$lr/entry_processor/.libs/libentryproc.a" "$lr/policies/.libs/libpolicies.a" \
        "$lr/chglog_reader/.libs/libchglog_rd.a" \
        "$lr/robinhood/.libs/librbhhelpers.a" "$lr/list_mgr/.libs/liblistmgr.a" "$lr/common/.libs/libcommontools.a" \
        "$lr/cfg_parsing/.libs/libconfigparsing.a" -Wl,--end-group \
        $(pkg-config --libs glib-2.0 gmodule-2.0 gthread-2.0) -L"$L/lib64" -Wl,-rpath,"$L/lib64" -llustreapi \
        -lmariadb -lz -lpthread -ldl -lm -ljemalloc
    gcc -O1 -Wall -shared -fPIC -I"$L/include" -o /build/difftest-c-lustre/fakelustre.so "$here/c/fakelustre.c" -ldl
    # the C cfgload of the Lustre build (its ChangeLog module, stage 5c)
    gcc -O1 -Wall -DHAVE_CONFIG_H -D_MYSQL -D_MYSQL5 -I/usr/include/mysql -I"$L/include" -I"$lr/include" \
        -I"$lr/list_mgr" -I"$lr/cfg_parsing" -I"$lr/entry_processor" \
        -DPOLICY_LOADER_C="\"$lr/policies/policy_loader.c\"" $(pkg-config --cflags glib-2.0) \
        -o /build/difftest-c-lustre/cfgload "$here/c/cfgload.c" \
        -Wl,--start-group "$lr/cfg_parsing/.libs/librbhcfg.a" "$lr/fs_scan/.libs/libfsscan.a" \
        "$lr/entry_processor/.libs/libentryproc.a" "$lr/policies/.libs/libpolicies.a" \
        "$lr/chglog_reader/.libs/libchglog_rd.a" \
        "$lr/robinhood/.libs/librbhhelpers.a" "$lr/list_mgr/.libs/liblistmgr.a" "$lr/common/.libs/libcommontools.a" \
        "$lr/cfg_parsing/.libs/libconfigparsing.a" -Wl,--end-group \
        $(pkg-config --libs glib-2.0 gmodule-2.0 gthread-2.0) -L"$L/lib64" -Wl,-rpath,"$L/lib64" -llustreapi \
        -lmariadb -lz -lpthread -ldl -lm -ljemalloc
    bash "$here/setup_lustre.sh" "$lref" /build/difftest-c-lustre/dbtest

    # the features configure gives a Lustre build (with Lustre/HSM)
    features=""
    for crate in lamplighter-common lamplighter-config lamplighter-listmgr lamplighter-tools lamplighter-engine; do
        features="$features $crate/lustre $crate/fid $crate/changelogs"
    done
    features="$features lamplighter-config/lhsm lamplighter-engine/lhsm"
    echo "building the Rust candidates, Lustre build"
    (cd "$cur/rust" && \
     LAMPLIGHTER_VERSION="$version" LAMPLIGHTER_RELEASE="$release" \
     LAMPLIGHTER_BUILD_DATE="$(date --utc --date "@$SOURCE_DATE_EPOCH" '+%F %T')" \
     LAMPLIGHTER_LUSTRE_VERSION="$(sed -n 's/^LVERSION = //p' "$lref/Makefile")" CARGO_TARGET_DIR="$target-lustre" \
     RUSTFLAGS="-L $L/lib64 -C link-arg=-Wl,-rpath,$L/lib64" \
     cargo build -q --release --locked --workspace --bins --examples --features "$features")
    # (stage 6i: the Lustre build's schema cases, on the Lustre test database)
    bash "$here/schema_cases_lustre.sh"
    python3.12 "$here/difftest.py" --ref "$lref" --cur "$cur" --rust "$target-lustre/release" \
        --cload /build/difftest-c-lustre/cfgload --cdb /build/difftest-c-lustre/dbtest "$here"/cases-lustre/*.toml
    # Stage 5c: differential fuzzing of the ChangeLog module (Lustre builds)
    (cd "$here/config-cases/inc" && python3.12 "$here/fuzz_config.py" \
        --cdump /build/difftest-c-lustre/cfgload --rdump "$target-lustre/release/examples/cfgload" --args chglog \
        --iterations "${FUZZ_ITERATIONS:-10000}" --seed "${FUZZ_SEED:-1}" \
        "$here/config-cases/chglog/*.conf" "$here/config-cases/chglog-fixed/*.conf" "$src/doc/templates/**/*.conf")

    # Stage 5c: Lustre scans, the Rust engine against the engine reference's
    # Lustre build (FIDs and layouts from c/fakelustre.so)
    bash "$here/build_reference.sh" "$etag" lustre
    elr=/build/reference/$etag-lustre/src
    gcc -O1 -Wall -DHAVE_CONFIG_H -D_MYSQL -D_MYSQL5 -I/usr/include/mysql -I"$L/include" -I"$elr/include" \
        -I"$elr/list_mgr" -I"$elr/cfg_parsing" $(pkg-config --cflags glib-2.0) \
        -o /build/difftest-c-lustre/dbtest-engine "$here/c/dbtest.c" \
        -Wl,--start-group "$elr/cfg_parsing/.libs/librbhcfg.a" "$elr/fs_scan/.libs/libfsscan.a" \
        "$elr/entry_processor/.libs/libentryproc.a" "$elr/policies/.libs/libpolicies.a" \
        "$elr/chglog_reader/.libs/libchglog_rd.a" \
        "$elr/robinhood/.libs/librbhhelpers.a" "$elr/list_mgr/.libs/liblistmgr.a" "$elr/common/.libs/libcommontools.a" \
        "$elr/cfg_parsing/.libs/libconfigparsing.a" -Wl,--end-group \
        $(pkg-config --libs glib-2.0 gmodule-2.0 gthread-2.0) -L"$L/lib64" -Wl,-rpath,"$L/lib64" -llustreapi \
        -lmariadb -lz -lpthread -ldl -lm -ljemalloc
    python3.12 "$here/scantest.py" --lustre --ref "/build/reference/$etag-lustre" \
        --dbtest /build/difftest-c-lustre/dbtest-engine \
        --cand "${SCAN_CANDIDATE:-$target-lustre/release/lamplighter}" "$here"/scan-cases-lustre/*.toml

    # The daemon's changelog processing, checked by its result on replayed
    # changelog records (migrations to another MDT): the C engine's Lustre
    # build (the engine reference: the C sources left the tree in 1.4.0),
    # then the Rust daemon (stage 5c), which reads the records and rescans
    # after C's first scan
    python3.12 "$here/chglogtest.py" --engine "/build/reference/$etag-lustre"
    python3.12 "$here/chglogtest.py" --engine "/build/reference/$etag-lustre" \
        --cand "${SCAN_CANDIDATE:-$target-lustre/release/lamplighter}"
fi
