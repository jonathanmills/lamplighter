# -*- mode: c; c-basic-offset: 4; indent-tabs-mode: nil; -*-
# vim:expandtab:shiftwidth=4:tabstop=4:
# Process this file with autoconf to produce a configure script.

AC_PREREQ(2.59)

# Lamplighter is based on the Robinhood Policy Engine 3.2.0 (CEA). From
# 1.4.0 it is written in Rust (doc/RUST-PLAN.md): configure decides what
# the C engine's configure decided (Lustre, FID, changelog and Lustre/HSM
# support), which cargo gets as the crates' features (RUST_FEATURES), and
# the installation directories; cargo builds the programs.
AC_INIT( [lamplighter], [1.3.4], [https://github.com/jonathanmills/lamplighter/issues])
RELEASE="1"
AC_SUBST(RELEASE)

AC_CONFIG_AUX_DIR([autotools])
AC_CONFIG_MACRO_DIR([autotools/m4])
AC_CONFIG_SRCDIR([rust/Cargo.toml])

AM_INIT_AUTOMAKE([-Wall -Werror tar-pax foreign subdir-objects])
m4_ifdef([AM_SILENT_RULES], [AM_SILENT_RULES([yes])])

AC_PREFIX_DEFAULT([/usr])

AC_CONFIG_FILES([Makefile
         rust/Makefile
         doc/Makefile
         doc/templates/Makefile
         scripts/Makefile
         scripts/lamplighter.service
         scripts/lamplighter@.service
         scripts/sysconfig_lamplighter
         scripts/lamplighter-cksum.sh
         tests/Makefile
         tests/test_suite/Makefile
         man/Makefile
         lamplighter.spec])

AC_ARG_ENABLE([dist],
              AC_HELP_STRING([--enable-dist], [Only configure enough for make dist]),
              [],
              [enable_dist="no"])

# cargo, from RHEL's rust-toolset (crates vendored in the tarball)
AC_PATH_PROG([CARGO], [cargo])
test -z "$CARGO" && AC_MSG_ERROR([cargo not found: install rust-toolset])

AS_IF([test "x$enable_dist" = xyes], [
AC_OUTPUT
exit
])

# a C compiler: for the library checks below (and as cargo's linker)
AC_PROG_CC

# the libraries the Rust code links: GLib (the configuration's shell
# parsing, the commands it spawns), MariaDB's client, zlib (gzip copies)
PKG_CHECK_MODULES(GLIB2, [glib-2.0 >= 2.16])
AC_CHECK_LIB([z], [gzdopen], [], [AC_MSG_ERROR([zlib is required (zlib-devel)])])
AC_CHECK_LIB([mariadb], [mysql_real_connect], [],
             [AC_MSG_ERROR([MariaDB's client library is required (mariadb-connector-c-devel)])])

AC_ARG_ENABLE([common-rpms], AS_HELP_STRING([--disable-common-rpms],
              [Disable build of common RPMs, only build FS specific packages]),
              [common_rpms="$enableval"],[common_rpms="yes"])
AM_CONDITIONAL(COMMON_RPMS,test  "x$common_rpms" = "xyes")

DV_CMD="stat -c %Y-%s"
AC_ARG_ENABLE( [data-version], AS_HELP_STRING([--disable-data-version],
               [Disable the use of llapi_get_data_version()]),
               [support_dv="$enableval"],[support_dv="yes"] )

build_lustre="OFF"
build_backup="OFF"
build_lhsm="OFF"

AC_ARG_ENABLE([lustre], AS_HELP_STRING([--disable-lustre],
              [Disable all lustre specific features]),
              [support_lustre="$enableval"],[support_lustre="yes"])

# default input option is --scan
INPUT_OPT="--scan"

# backup (HSM lite) requires Lustre + FID support
# lustre_hsm requires Lustre >= 2.5
if test "x$support_lustre" = "xyes" ; then

    # Lustre location
    AC_ARG_WITH( [lustre], AS_HELP_STRING([--with-lustre=<lustre_src_dir>],[indicate alternative location for lustre]),
                 LDIR="$withval")

    if test -n "$LDIR"; then
        CFLAGS="$CFLAGS -I$LDIR/lustre/include"
        LDFLAGS="$LDFLAGS -L$LDIR/lustre/utils"
    fi

    AC_CHECK_LIB([lustreapi], [llapi_obd_statfs], [have_liblustre_api="yes"])
    AM_CONDITIONAL( LUSTRE, test  "x$have_liblustre_api" = "xyes" )
    AC_SUBST(LUSTRE)

    if test "x$have_liblustre_api" = "xyes" ; then
        build_lustre="ON"

        # this defines LVERSION variable
        if test -z "$LDIR" ; then
            AX_LUSTRE_VERSION
        else
            # get version from sources
            AX_LUSTRE_SRC_VERSION("$LDIR")
        fi

        LDEFINES=""
        if test -n "$LVERSION"; then
            LDEFINES="--define=\"lversion $LVERSION\""
        fi
        if test -n "$LPACKAGE"; then
            LDEFINES="$LDEFINES --define=\"lpackage $LPACKAGE\""
        fi
        AC_SUBST(LDEFINES)

        AC_ARG_ENABLE( [fid-support], AS_HELP_STRING([--disable-fid-support],
                       [Don't address files by fid]),
                       fid_support="$enableval", fid_support="yes" )
        if test "x$fid_support" = "xyes" ; then
            AC_CHECK_LIB([lustreapi], [llapi_fid2path], [have_fid="yes"])
            test "x$have_fid" = "xyes" && build_backup="ON"
        fi

        AC_ARG_ENABLE( [changelogs], AS_HELP_STRING([--disable-changelogs],[Don't use ChangeLogs]),
                       use_changelogs=$enableval, use_changelogs='yes' )
        if test "x$use_changelogs" == "xyes" ; then
            AC_CHECK_LIB([lustreapi],[llapi_changelog_start],[have_llapi_changelog_start="yes"])
            if test "x$have_llapi_changelog_start" = "xyes"; then
                # default option for sysconfig
                INPUT_OPT="--readlog"
            fi
            if test "x$have_llapi_changelog_start" = "xyes" && \
               test "x$have_fid" != "xyes"; then
                AC_MSG_ERROR([Conflicting options: fid must be enabled for enabling MDT changelogs management])
            fi
        fi

        if test "x$support_dv" = "xyes" ; then
            AC_CHECK_LIB([lustreapi], [llapi_get_data_version], [have_data_version="yes"])
        fi
        test "x$have_data_version" = "xyes" && DV_CMD="lfs data_version"

        AC_ARG_ENABLE([mds-stat], AS_HELP_STRING([--enable-mds-stat], [ioctl() to MDC instead of POSIX stat()]),
                      [mds_stat="$enableval"], [mds_stat="no"])

        # Lustre/HSM needs Lustre 2.5.0: llapi_hsm_state_get_fd()
        AC_CHECK_LIB([lustreapi], llapi_hsm_state_get_fd, [have_lustre_hsm="yes"])
        test "x$have_lustre_hsm" = "xyes" && build_lhsm="ON"
    fi

    AM_CONDITIONAL(CHANGELOGS,  test  "x$have_llapi_changelog_start" = "xyes" )
    AM_CONDITIONAL(LUSTRE_HSM,  test "x$have_lustre_hsm" = "xyes")
    AM_CONDITIONAL(HSM_LITE,    test "x$have_fid" = "xyes")
else
    AM_CONDITIONAL(LUSTRE, test 0 = 1 )
    AM_CONDITIONAL(CHANGELOGS, test 0 = 1 )
    AM_CONDITIONAL(LUSTRE_HSM,     test 0 = 1)
    AM_CONDITIONAL(HSM_LITE,    test 0 = 1)
fi # end of Lustre support

AC_SUBST(DV_CMD)
AC_SUBST(INPUT_OPT)

AS_AC_EXPAND(CONFDIR, $sysconfdir)
if test $prefix = NONE && test "$CONFDIR" = "/usr/etc"  ; then
    CONFDIR="/etc"
fi
AC_MSG_NOTICE([Using config dir $CONFDIR])
AC_SUBST(CONFDIR)

AS_AC_EXPAND(SBINDIR, $sbindir)
AC_SUBST(SBINDIR)

AS_AC_EXPAND(LIBDIR, $libdir)
AC_SUBST(LIBDIR)

if test "$ac_configure_args" = "" ; then
    ac_configure_args="''"
fi
# for exporting to Makefile.in
AC_SUBST(ac_configure_args)
# the Lustre version, for the Rust tools' --version (empty without Lustre)
AC_SUBST(LVERSION)
# the crates' cargo features (Lustre, FID and changelog support)
RUST_FEATURES=""
for crate in lamplighter-common lamplighter-config lamplighter-listmgr lamplighter-tools lamplighter-engine; do
    test "x$have_liblustre_api" = "xyes" && RUST_FEATURES="$RUST_FEATURES $crate/lustre"
    test "x$have_fid" = "xyes" && RUST_FEATURES="$RUST_FEATURES $crate/fid"
    test "x$have_llapi_changelog_start" = "xyes" && RUST_FEATURES="$RUST_FEATURES $crate/changelogs"
done
test "x$mds_stat" = "xyes" && RUST_FEATURES="$RUST_FEATURES lamplighter-config/mds_stat"
# Lustre/HSM: its status manager, actions and tools (lhsmtool_cmd)
test "x$have_lustre_hsm" = "xyes" && RUST_FEATURES="$RUST_FEATURES lamplighter-config/lhsm lamplighter-engine/lhsm"
RUST_FEATURES=`echo $RUST_FEATURES`
AC_SUBST(RUST_FEATURES)

AC_OUTPUT

AC_MSG_NOTICE([Summary:])
AC_MSG_NOTICE([Lustre     support is $build_lustre])
AC_MSG_NOTICE([Backup     support is $build_backup])
AC_MSG_NOTICE([Lustre/HSM support is $build_lhsm])

exit 0
