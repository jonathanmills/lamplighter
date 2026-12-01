#!/bin/bash
# SPDX-License-Identifier: CECILL-C
# Copyright (C) 2026 Jonathan Mills
#
# Build Lustre's user-space parts (liblustreapi and its headers) for the
# Lustre flavour of the side-by-side tests (doc/RUST-PLAN.md), from
# Whamcloud's source RPM: no kernel modules, no mounted filesystem.
# Installed in a private root, /build/lustre/root, so the POSIX builds of
# the workbench never see it. Cached: a second run does nothing.
#
# Usage: build_lustre.sh [version]   (default 2.17.0)

set -euo pipefail
ver=${1:-2.17.0}
top=/build/lustre
root=$top/root
if [[ -f $root/.built && $(cat "$root/.built") == "$ver" ]]; then
    echo "Lustre $ver user space already in $root"
    exit 0
fi
echo "building Lustre $ver user space in $root"
mkdir -p "$top"
cd "$top"
srpm=lustre-$ver-1.src.rpm
[[ -f $srpm ]] || curl -sSf -O "https://downloads.whamcloud.com/public/lustre/lustre-$ver/el9.7/client/SRPMS/$srpm"
rm -rf "lustre-$ver" "$root"
rpm2cpio "$srpm" | cpio -id "lustre-$ver.tar.gz" 2>/dev/null
tar xzf "lustre-$ver.tar.gz"
cd "lustre-$ver"
L=$PWD
# - has_fscrypt_support: configure insists on in-kernel fscrypt whenever
#   modules are disabled (a bug in 2.17's LC_CONFIG_CRYPTO)
# - the UAPI headers are on the include path only in module builds
has_fscrypt_support=yes CPPFLAGS="-I$L/lnet/include/uapi -I$L/lustre/include/uapi" \
    ./configure --disable-modules --disable-server --disable-tests --disable-doc --disable-iokit \
    --disable-gss --disable-gss-keyring --enable-crypto=no --prefix=/usr --libdir=/usr/lib64 >/dev/null
make -j"$(nproc)" >/dev/null 2>&1 || { make 2>&1 | tail -30; exit 1; }
make install DESTDIR="$root" >/dev/null
# libtool archives point at /usr/lib64, outside the private root
rm -f "$root"/usr/lib64/*.la
echo "$ver" > "$root/.built"
echo "Lustre $ver user space built in $root"
