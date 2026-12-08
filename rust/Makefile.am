# SPDX-License-Identifier: CECILL-C
# Copyright (C) 2026 Jonathan Mills
#
# Lamplighter's Rust workspace (doc/RUST-PLAN.md), built with cargo.
#
# make passes what configure decided (version, release, build date, Lustre,
# FID and changelog support) so the Rust and C tools of one build agree.
# cargo runs in the source directory, where it finds .cargo/config.toml:
# `make dist` writes that file and the vendored crates (cargo vendor) into
# the tarball, so a build from the tarball (and rpmbuild --rebuild) needs
# no network. A git checkout builds online as usual.

EXTRA_DIST = Cargo.toml Cargo.lock crates tools

if RUST

# CONFDIR, not sysconfdir: configure turns the default /usr/etc into
# /etc, as the C code's SYSCONFDIR (the Rust tools looked for their
# configuration in /usr/etc/lamplighter.d from 1.1.0 to 1.3.1)
DATE = `date --utc --date @$${SOURCE_DATE_EPOCH:-$$(date +%s)} '+%F %T'`
CARGO_ENV = LAMPLIGHTER_VERSION="$(PACKAGE_VERSION)" LAMPLIGHTER_RELEASE="$(RELEASE)" \
	LAMPLIGHTER_BUILD_DATE="$(DATE)" LAMPLIGHTER_LUSTRE_VERSION="$(LVERSION)" \
	LAMPLIGHTER_SYSCONFDIR="$(CONFDIR)" LAMPLIGHTER_PKGLIBDIR="$(pkglibdir)" \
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

# The Rust tools that replace C ones (doc/RUST-PLAN.md): lux-du, lux-find
# and lux-report, in bindir. lux-report was lamplighter-report in sbindir
# until 1.3.0; that name stays, as a link to it (doc/COMPATIBILITY.md).
RUST_BIN = lux-du lux-find lux-report

install-exec-local:
	$(MKDIR_P) "$(DESTDIR)$(bindir)" "$(DESTDIR)$(sbindir)"
	for b in $(RUST_BIN); do \
		$(INSTALL_PROGRAM) "$(abs_builddir)/target/release/$$b" "$(DESTDIR)$(bindir)/$$b" || exit 1; \
	done
	rm -f "$(DESTDIR)$(sbindir)/lamplighter-report"
	ln -s "$$(realpath -m --relative-to='$(sbindir)' '$(bindir)')/lux-report" \
		"$(DESTDIR)$(sbindir)/lamplighter-report"

uninstall-local:
	for b in $(RUST_BIN); do rm -f "$(DESTDIR)$(bindir)/$$b"; done
	rm -f "$(DESTDIR)$(sbindir)/lamplighter-report"

clean-local:
	-rm -rf target

dist-hook:
	d=$$(cd "$(distdir)" && pwd) && mkdir -p "$$d/.cargo" && \
	cd "$(srcdir)" && "$(CARGO)" vendor --locked "$$d/vendor" | \
	sed 's|^directory = .*|directory = "vendor"|' > "$$d/.cargo/config.toml"

endif
