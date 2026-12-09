#!/bin/bash
# SPDX-License-Identifier: CECILL-C
# Copyright (C) 2026 Jonathan Mills
#
# Build the test-node kit (stage 6h, rust/nodekit/README.md) on a build
# host: never on the test node. Needs, as for an RPM build: gcc,
# mariadb-devel, lustre-devel (the node's Lustre version), and Rust
# (rust-toolset). From a git checkout, cargo fetches the few crates
# (crates.io) once; from a release tarball, they are vendored (offline).
#
# Usage: rust/nodekit/build.sh [outdir]   (default: the current directory)
# Makes lamplighter-nodekit-<version>.tar.gz: nodekit.py, the example
# settings, the README, the Rust test daemon (Lustre build, with Lustre/HSM
# as configure builds it) and the tripwire shim (c/sqllog.so).

set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
src=$(cd "$here/../.." && pwd)
out=$(cd "${1:-.}" && pwd)
ver=$(sed -n 's/^AC_INIT( *\[lamplighter\], *\[\([^]]*\)\].*/\1/p' "$src/configure.ac")
rel=$(sed -n 's/^RELEASE="\(.*\)"/\1/p' "$src/configure.ac")
desc=$(git -C "$src" describe --always --dirty 2>/dev/null || echo unknown)
name=lamplighter-nodekit-$desc
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/$name/bin" "$stage/$name/lib"

features=""
for crate in lamplighter-common lamplighter-config lamplighter-listmgr lamplighter-tools lamplighter-engine; do
    features="$features $crate/lustre $crate/fid $crate/changelogs"
done
features="$features lamplighter-config/lhsm lamplighter-engine/lhsm"
lver=${LUSTRE_VERSION:-}
for p in lustre-devel lustre-client lustre; do
    if [[ -z $lver ]] && rpm -q "$p" >/dev/null 2>&1; then lver=$(rpm -q --qf '%{VERSION}' "$p"); fi
done
echo "building the Rust test daemon ($ver-$rel, Lustre $lver)"
(cd "$src/rust" && \
 LAMPLIGHTER_VERSION="$ver" LAMPLIGHTER_RELEASE="$rel" LAMPLIGHTER_LUSTRE_VERSION="$lver" \
 CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$src/rust/target-nodekit}" \
 cargo build -q --release --locked $(test -d vendor && echo --offline) --workspace --example lamplighter \
     --features "$features")
cp "${CARGO_TARGET_DIR:-$src/rust/target-nodekit}/release/examples/lamplighter" "$stage/$name/bin/lamplighter-rust"
gcc -O1 -Wall -shared -fPIC -o "$stage/$name/lib/sqllog.so" "$src/rust/difftest/c/sqllog.c" -ldl
cp "$here/nodekit.py" "$here/nodekit.conf.example" "$here/README.md" "$stage/$name/"
chmod 755 "$stage/$name/nodekit.py"
echo "$desc" > "$stage/$name/VERSION"
(cd "$stage/$name" && sha256sum bin/lamplighter-rust lib/sqllog.so nodekit.py > SHA256SUMS)
tar -C "$stage" -czf "$out/$name.tar.gz" "$name"
echo "kit: $out/$name.tar.gz"
