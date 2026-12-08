# sbin commands in section 8, bin commands in section 1
dist_man_MANS=lamplighter.8 lamplighter-diff.8 lux-find.1 lux-du.1 lux-report.1
# lamplighter-report(8): the name lux-report had until 1.3.0, a pointer to it
dist_man_MANS+=lamplighter-report.8

if LUSTRE_HSM
dist_man_MANS+=lhsmtool_cmd.1
endif

# Manually generate man pages from each executable --help
manpages:
	export VERSION=${VERSION}; ../scripts/make_mans.sh
