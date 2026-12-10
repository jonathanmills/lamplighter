# SPDX-License-Identifier: CECILL-C
# Copyright (C) 2026 Jonathan Mills
#
# Lamplighter's programs (doc/RUST-PLAN.md: all of them Rust from 1.4.0),
# built with cargo.
#
# make passes what configure decided (version, release, build date, Lustre,
# FID, changelog and Lustre/HSM support) as the crates' environment and
# features.
# cargo runs in the source directory, where it finds .cargo/config.toml:
# `make dist` writes that file and the vendored crates (cargo vendor) into
# the tarball, so a build from the tarball (and rpmbuild --rebuild) needs
# no network. A git checkout builds online as usual.

EXTRA_DIST = Cargo.toml Cargo.lock crates tools

# CONFDIR, not sysconfdir: configure turns the default /usr/etc into
# /etc, as the C code's SYSCONFDIR (the Rust tools looked for their
# configuration in /usr/etc/lamplighter.d from 1.1.0 to 1.3.1)
DATE = `date --utc --date @$${SOURCE_DATE_EPOCH:-$$(date +%s)} '+%F %T'`
CARGO_ENV = LAMPLIGHTER_VERSION="$(PACKAGE_VERSION)" LAMPLIGHTER_RELEASE="$(RELEASE)" \
	LAMPLIGHTER_BUILD_DATE="$(DATE)" LAMPLIGHTER_LUSTRE_VERSION="$(LVERSION)" \
	LAMPLIGHTER_SYSCONFDIR="$(CONFDIR)" \
	CARGO_TARGET_DIR="$(abs_builddir)/target"
# Offline when building from a tarball with vendored crates. RUST_FEATURES
# comes from configure (Lustre, FID and changelog support).
CARGO_FLAGS = --release --locked $$(test -d "$(srcdir)/vendor" && echo --offline) \
	--features "$(RUST_FEATURES)"

all-local:
	+cd "$(srcdir)" && $(CARGO_ENV) "$(CARGO)" build $(CARGO_FLAGS) --workspace

check-local:
	+cd "$(srcdir)" && $(CARGO_ENV) "$(CARGO)" test $(CARGO_FLAGS) --workspace
	cd "$(srcdir)" && python3 tools/check_licences.py Cargo.toml
	cd "$(srcdir)" && python3 tools/check_features.py Cargo.toml ../configure.ac

# The programs (doc/COMPATIBILITY.md): the read-only query tools in bindir
# (lux-du, lux-find, lux-report: lux-report was lamplighter-report in
# sbindir until 1.3.0, a name that stays as a link to it), the daemon and
# the admin tools in sbindir, and the Lustre/HSM copytool when the build
# has Lustre/HSM.
RUST_BIN = lux-du lux-find lux-report
RUST_SBIN = lamplighter lamplighter-diff lamplighter-undelete lamplighter-rebind
if LUSTRE_HSM
RUST_SBIN += lhsmtool_cmd
endif

install-exec-local:
	$(MKDIR_P) "$(DESTDIR)$(bindir)" "$(DESTDIR)$(sbindir)"
	for b in $(RUST_BIN); do \
		$(INSTALL_PROGRAM) "$(abs_builddir)/target/release/$$b" "$(DESTDIR)$(bindir)/$$b" || exit 1; \
	done
	for b in $(RUST_SBIN); do \
		$(INSTALL_PROGRAM) "$(abs_builddir)/target/release/$$b" "$(DESTDIR)$(sbindir)/$$b" || exit 1; \
	done
	rm -f "$(DESTDIR)$(sbindir)/lamplighter-report"
	ln -s "$$(realpath -m --relative-to='$(sbindir)' '$(bindir)')/lux-report" \
		"$(DESTDIR)$(sbindir)/lamplighter-report"

uninstall-local:
	for b in $(RUST_BIN); do rm -f "$(DESTDIR)$(bindir)/$$b"; done
	for b in $(RUST_SBIN); do rm -f "$(DESTDIR)$(sbindir)/$$b"; done
	rm -f "$(DESTDIR)$(sbindir)/lamplighter-report"

clean-local:
	-rm -rf target

dist-hook:
	d=$$(cd "$(distdir)" && pwd) && mkdir -p "$$d/.cargo" && \
	cd "$(srcdir)" && "$(CARGO)" vendor --locked "$$d/vendor" | \
	sed 's|^directory = .*|directory = "vendor"|' > "$$d/.cargo/config.toml"
