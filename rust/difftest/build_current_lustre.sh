#!/bin/bash
# SPDX-License-Identifier: CECILL-C
# Copyright (C) 2026 Jonathan Mills
#
# Build the current C engine (the repository as it is, uncommitted changes
# included) with Lustre and changelogs, against the Lustre user space of
# build_lustre.sh, for the daemon's changelog tests (chglogtest.py).
# Runs in the dev workbench; incremental: a second run rebuilds only what
# changed.
#
# Usage: build_current_lustre.sh [source]   (default /src)  ->  /build/current-lustre/

set -euo pipefail
src=${1:-/src}
out=/build/current-lustre
L=/build/lustre/root/usr

mkdir -p "$out"
# (no --delete: the build's own files live there too)
rsync -a --exclude=.git --exclude=.claude --exclude=node_modules --exclude=target --exclude=dist \
    "$src"/ "$out"/
cd "$out"
if [[ ! -f config.status ]]; then
    echo "configuring the current engine, Lustre build, in $out"
    sh autogen.sh >/dev/null 2>&1
    CPPFLAGS="-I$L/include" CFLAGS="-I$L/include" LDFLAGS="-L$L/lib64 -Wl,-rpath,$L/lib64" \
        ./configure --disable-rust >/dev/null
fi
make -j"$(nproc)" >/dev/null 2>&1 || { make 2>&1 | tail -30; exit 1; }
echo "current engine, Lustre build, in $out"
