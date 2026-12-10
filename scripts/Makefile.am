
EXTRA_DIST= lamplighter.service		\
	lamplighter@.service			\
	lamplighter.logrotate			\
	sysconfig_lamplighter			\
	sysconfig_lamplighter.in		\
	demo/disk_usage.sh			\
	demo/migr_purge.sh			\
	demo/rh.migr_purge.conf			\
	demo/write_data.sh  			\
    cmd2man.sh make_mans.sh fix_man_options.sh  \
    lamplighter-cksum.sh.in


dist_sbin_SCRIPTS=lamplighter-cksum.sh

if COMMON_RPMS
dist_sbin_SCRIPTS+=lamplighter-config
endif

if HSM_LITE
dist_sbin_SCRIPTS+=lamplighter-ext-tool lamplighter-ext-tool-svr lamplighter-ext-tool-clnt
endif

all-local: lamplighter-cksum.sh
	chmod 755 lamplighter-cksum.sh
