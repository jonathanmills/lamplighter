ACLOCAL_AMFLAGS = -I autotools/m4

SUBDIRS=rust scripts tests man doc

rpm_dir=`pwd`/rpms

if LUSTRE
  rpmbuild_opt=--with lustre @LDEFINES@
else
  rpmbuild_opt=--without lustre
endif

if !COMMON_RPMS
  rpmbuild_opt+=--without common_rpms
endif

if LUSTRE_HSM
  rpmbuild_opt += --with lhsm
else
  rpmbuild_opt += --without lhsm
endif
if HSM_LITE
  rpmbuild_opt += --with backup
else
  rpmbuild_opt += --without backup
endif
rpmbuild_opt += --define="configure_flags @ac_configure_args@"

new: clean all

mydist:
	umask 022; \
	TAR_OPTIONS='--owner=0 --group=0 --numeric-owner --mode=u+rw,go+r-ws' $(MAKE) dist-gzip

rpms: lamplighter.spec mydist
	mkdir -p $(rpm_dir)/BUILD $(rpm_dir)/SPECS $(rpm_dir)/SRPMS $(rpm_dir)/RPMS
	rpmbuild $(rpmbuild_opt) --define="_topdir $(rpm_dir)" \
		--define="_prefix $(prefix)" --define="_sysconfdir @CONFDIR@" \
		-ta $(distdir).tar.gz

rpm: lamplighter.spec mydist
	mkdir -p $(rpm_dir)/BUILD $(rpm_dir)/SPECS $(rpm_dir)/SRPMS $(rpm_dir)/RPMS
	rpmbuild $(rpmbuild_opt) --define="_topdir $(rpm_dir)" --define="_prefix $(prefix)" \
		--define="_sysconfdir @CONFDIR@" -tb $(distdir).tar.gz

srpm: lamplighter.spec mydist
	mkdir -p $(rpm_dir)/SRPMS $(rpm_dir)/SOURCES
	cp -f $(distdir).tar.gz $(rpm_dir)/SOURCES/.
	rpmbuild --without lustre --define="_topdir $(rpm_dir)" -bs lamplighter.spec

# The web UI's source RPM (needs only rpm-build): webui/packaging/make-srpm.sh
webui-srpm:
	$(top_srcdir)/webui/packaging/make-srpm.sh

mans:
	chmod +x ./scripts/make_mans.sh && ./scripts/make_mans.sh

# Wildcard paths need to be prefixed with $(srcdir) for out-of-tree make dist
EXTRA_DIST= lamplighter.spec lamplighter.spec.in \
	autogen.sh \
	LICENSE.fr.txt LICENSE.en.txt README.md \
	doc/admin_guides \
	ChangeLog \
	$(srcdir)/man/*.1
