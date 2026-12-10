#!/bin/bash
# SPDX-License-Identifier: CECILL-C
# Copyright (C) 2026 Jonathan Mills
#
# The test-node kit, end to end in the dev workbench (devenv.sh nodekit-test),
# before any version is handed to the maintainer: every phase, on the fake
# Lustre (rust/difftest/c/fakelustre.c), against the engine reference's C
# Lustre build (v1.2.0) standing in for the installed engine; then the
# refusals. A "production" filesystem and database are made for it; the
# test checks they are the same after every phase (the kit only reads them).
#
# Expects the Lustre builds of rust/difftest/run.sh (the reference, the Rust
# candidates, fakelustre.so).

set -euo pipefail
src=/src
kitsrc=$src/rust/nodekit
top=/build/nodekit-test
kit=$top/kit
fs=/build/scantree/nodekit-fs
cref=/build/reference/v1.2.0-lustre
cand=/build/difftest-target-lustre/release/lamplighter
prod=robinhood_nodekit_prod
my() { mysql -h mariadb -u root -pdevroot -N -B "$@"; }
fail() { echo "FAIL: $*"; exit 1; }
pass() { echo "  PASS  $*"; }

for f in "$cref/src/robinhood/lamplighter" "$cand" /build/difftest-c-lustre/fakelustre.so; do
    [[ -e $f ]] || fail "$f missing: run devenv.sh rust-test first (its Lustre part)"
done

# the kit, as build.sh lays it out (the Rust binary already built)
rm -rf "$top"
mkdir -p "$kit/bin" "$kit/lib"
cp "$cand" "$kit/bin/lamplighter-rust"
gcc -O1 -Wall -shared -fPIC -o "$kit/lib/sqllog.so" "$src/rust/difftest/c/sqllog.c" -ldl
cp "$kitsrc/nodekit.py" "$kitsrc/nodekit.conf.example" "$kitsrc/README.md" "$kit/"
echo "devtest" > "$kit/VERSION"

# the "production" filesystem, its FID links (the stand-in's) and database
rm -rf "$fs"
mkdir -p "$fs"/{proj/a,proj/b,scratch/old,home/u1}
old=$(( $(date +%s) - 90 * 86400 ))
for f in proj/a/f1 proj/a/f2 proj/b/big scratch/old/x1 scratch/old/x2 home/u1/notes scratch/recent; do
    head -c $(( RANDOM % 5000 + 1 )) /dev/urandom > "$fs/$f"
done
touch -d "@$old" "$fs"/scratch/old/x1 "$fs"/scratch/old/x2 "$fs"/proj/a/f1
cat > "$top/fidlinks" <<EOF
#!/bin/bash
# (the stand-in opens entries by FID through <fs>/.lustre/fid links)
cd $fs && rm -rf .lustre && mkdir -p .lustre/fid
find . -path ./.lustre -prune -o \( -type f -o -type d \) -print | while read -r f; do
    [[ \$f == . ]] && continue
    if [[ -f \$f ]]; then ln "\$f" ".lustre/fid/[0x200000400:0x\$(printf %x \$(stat -c %i "\$f")):0x0]"; fi
done
EOF
chmod 755 "$top/fidlinks"
"$top/fidlinks"
my -e "DROP DATABASE IF EXISTS $prod; CREATE DATABASE $prod; GRANT ALL PRIVILEGES ON $prod.* TO 'robinhood'@'%';
       GRANT ALL PRIVILEGES ON \`lamplighter\\_nodekit\\_%\`.* TO 'robinhood'@'%';"
for d in $(my -e "SHOW DATABASES LIKE 'lamplighter\\_nodekit\\_%'"); do my -e "DROP DATABASE $d"; done
mkdir -p /etc/lamplighter.d
cat > "$top/prod.conf" <<EOF
General { fs_path = $fs; fs_type = lustre; check_mounted = no; }
Log { debug_level = EVENT; log_file = $top/prod.log; report_file = $top/prod.report; alert_file = $top/prod.alert; }
ListManager {
    MySQL { server = mariadb; db = $prod; user = robinhood; password_file = /devenv/engine/db.password; engine = InnoDB; }
}
%include "$src/doc/templates/includes/tmpfs.inc"
%include "$src/doc/templates/includes/lhsm.inc"
cleanup_parameters { nb_threads = 1; }
cleanup_rules {
    ignore { tree == "$fs/home" }
    rule default { condition { last_mod > 30d } }
}
cleanup_trigger { trigger_on = periodic; check_interval = 1h; }
lhsm_archive_rules { rule default { condition = true; } }
EOF
export LD_PRELOAD=/build/difftest-c-lustre/fakelustre.so LL_FAKE_LUSTRE="$fs:testfs" \
       NODEKIT_TEST_HOOK="$top/fidlinks"
# (the kit gets the C engine's modules from c_libdir, as from an unpacked
# 1.3.4 package on the node)
LD_LIBRARY_PATH="$cref/src/modules/.libs" \
"$cref/src/robinhood/lamplighter" -f "$top/prod.conf" --scan --once -L "$top/prod-scan.log" \
    || fail "the production scan"
printf '[client]\nhost=mariadb\nuser=root\npassword=devroot\n' > "$top/my.cnf"
cat > "$kit/nodekit.conf" <<EOF
[nodekit]
config = $top/prod.conf
c_engine = $cref/src/robinhood/lamplighter
c_libdir = $cref/src/modules/.libs
mysql_defaults = $top/my.cnf
work_dir = $top/work
daemon_seconds = 20
EOF
state() { (cd "$fs" && find . -mindepth 1 \( -path ./.lustre -o -path ./lamplighter-rusttest \) -prune \
           -o -printf '%p %s %T@ %i\n' | sort; \
           my -e "SELECT COUNT(*) FROM ENTRIES; SELECT varname, value FROM VARS ORDER BY varname" $prod); }
state > "$top/prod.before"
same_prod() {
    state > "$top/prod.now"
    diff -q "$top/prod.before" "$top/prod.now" >/dev/null || { diff "$top/prod.before" "$top/prod.now" | head; \
        fail "$1 changed the production filesystem or database"; }
}
phase() {  # phase <name> <expected exit code> [grep pattern in the output]
    set +e
    out=$(python3.12 "$kit/nodekit.py" -c "$kit/nodekit.conf" --yes "$1" 2>&1)
    rc=$?
    set -e
    echo "$out" | sed 's/^/        | /'
    [[ $rc == "$2" ]] || fail "nodekit $1: exit $rc, expected $2"
    [[ -z ${3:-} ]] || grep -q "$3" <<<"$out" || fail "nodekit $1: no '$3' in its output"
    same_prod "nodekit $1"
}

echo "== the phases"
phase check 0 "tripwire self-test"
pass check
phase dryrun 0 "SKIP   dry run lhsm_archive"
grep -q "PASS   dry run cleanup" <<<"$out" || fail "dry run cleanup did not pass"
pass "dryrun (cleanup compared, lhsm policies left out, production unchanged)"
phase sandbox 0 "EXPECT sandbox: purge after a file was replaced"
pass "sandbox"
phase daemon 0 "PASS   daemon: periodic purge, SIGTERM"
pass "daemon"

echo "== the reports name nothing of the site"
for t in "$top"/work/reports/*.tar.gz; do
    if tar -xzOf "$t" | grep -n -e "$fs" -e testfs -e "$prod" -e "$(hostname)" -e mariadb | head -3 | grep .; then
        fail "$t names the site"
    fi
done
pass "no filesystem path, fsname, database, host or server name in the reports"

echo "== refusals"
phase cleanup 0
[[ ! -e $fs/lamplighter-rusttest ]] || fail "cleanup left the sandbox"
[[ -z $(my -e "SHOW DATABASES LIKE 'lamplighter\\_nodekit\\_%'") ]] || fail "cleanup left databases"
pass "cleanup"
mkdir "$fs/lamplighter-rusttest" && touch "$fs/lamplighter-rusttest/precious"
"$top/fidlinks"; state > "$top/prod.before"
phase sandbox 2 "exists and was not made by the kit"
[[ -e $fs/lamplighter-rusttest/precious ]] || fail "the sandbox refusal removed something"
phase cleanup 0
[[ -e $fs/lamplighter-rusttest/precious ]] || fail "cleanup removed a sandbox the kit did not make"
rm -rf "$fs/lamplighter-rusttest"; "$top/fidlinks"; state > "$top/prod.before"
pass "a sandbox the kit did not make is neither used nor removed"
my -e "CREATE DATABASE lamplighter_nodekit_dry_c"
phase dryrun 2 "exists and was not made by the kit"
my -e "DROP DATABASE lamplighter_nodekit_dry_c"
pass "a database the kit did not make is neither used nor dropped"
sed -i "s|^policies =.*||; \$a policies = nosuch" "$kit/nodekit.conf"
phase dryrun 2 "is not defined"
sed -i '/^policies = nosuch/d' "$kit/nodekit.conf"
pass "an unknown policy stops the dry run"
python3.12 - "$kit" "$prod" <<'EOF'
import sys
sys.path.insert(0, sys.argv[1])
import nodekit
from pathlib import Path
k = nodekit.Kit(Path(sys.argv[1]) / "nodekit.conf", True)
for name in (sys.argv[2], "lamplighter_nodekit_meta", "other_db"):
    try:
        k.fresh_db(name, sys.argv[2])
    except nodekit.Stop:
        continue
    raise SystemExit(f"fresh_db accepted {name}")
site = nodekit.SiteConfig(k.site_conf)
try:
    site.scratch(site.db, Path("/tmp"))
except nodekit.Stop:
    pass
else:
    raise SystemExit("scratch() accepted the production database")
EOF
pass "the production database is never a scratch one"
# the tripwire's sandbox exception: strictly below, no "..", never the side's root
tw=$top/tw && mkdir -p "$tw/side/sub"
t() { LD_PRELOAD=$kit/lib/sqllog.so LL_TRIPWIRE=$tw LL_TRIPWIRE_ALLOW=$tw/side "$@" 2>&1 | grep -c TRIPWIRE || true; }
[[ $(t touch "$tw/side/sub/ok") == 0 ]] || fail "tripwire: a change below the sandbox side was stopped"
[[ $(t touch "$tw/side/../escape") == 1 ]] || fail "tripwire: '..' got through"
[[ $(t rmdir "$tw/side") == 1 ]] || fail "tripwire: the side's root could be removed"
[[ $(t touch "$tw/outside") == 1 ]] || fail "tripwire: a change outside the sandbox got through"
pass "the tripwire lets through only what is strictly below a side"
phase cleanup 0
echo "nodekit devtest: all passed"
