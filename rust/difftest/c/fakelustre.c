/*
 * SPDX-License-Identifier: CECILL-C
 * Copyright (C) 2026 Jonathan Mills
 *
 * fakelustre: an LD_PRELOAD stand-in for the few calls the read-only
 * tools make to a mounted Lustre filesystem, for the Lustre flavour of
 * the side-by-side tests (doc/RUST-PLAN.md). The C tools and the Rust
 * ones both make these calls (libc and liblustreapi), so both get the
 * same answers: the comparison checks that the Rust code handles them
 * exactly as C does, not that the answers are a real Lustre's.
 *
 * With $LL_FAKE_LUSTRE set to "<mount point>:<fsname>":
 * - getmntent() and getmntent_r() report that mount point as a Lustre
 *   mount of <fsname> ("fakemgs@tcp:/<fsname>");
 * - llapi_path2fid() and llapi_fd2fid() give the FID 0x200000400:<inode>:0
 *   (the ids of setup_lustre.sh's test database), and Lustre's own FIDs
 *   for the special directories <mount>/.lustre and <mount>/.lustre/fid;
 * - llapi_fid2path() finds the path with that inode under the mount point.
 * Without it, every call goes to the real function.
 */

#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <ftw.h>
#include <mntent.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>

#define FAKE_SEQ 0x200000400ULL

struct lu_fid {
    unsigned long long f_seq;
    unsigned int f_oid;
    unsigned int f_ver;
};

static char mnt[4096];
static char fsname[256];
static char fake_fsname[300];
static int fake = -1;

static int fake_on(void)
{
    if (fake == -1) {
        const char *v = getenv("LL_FAKE_LUSTRE");
        const char *colon = v ? strrchr(v, ':') : NULL;

        fake = 0;
        if (colon && colon != v && (size_t)(colon - v) < sizeof(mnt)) {
            memcpy(mnt, v, colon - v);
            mnt[colon - v] = '\0';
            snprintf(fsname, sizeof(fsname), "%s", colon + 1);
            snprintf(fake_fsname, sizeof(fake_fsname), "fakemgs@tcp:/%s", fsname);
            fake = 1;
        }
    }
    return fake;
}

static struct mntent *fix(struct mntent *m)
{
    if (m && fake_on() && m->mnt_dir && !strcmp(m->mnt_dir, mnt)) {
        m->mnt_type = "lustre";
        m->mnt_fsname = fake_fsname;
    }
    return m;
}

struct mntent *getmntent(FILE *fp)
{
    static struct mntent *(*real)(FILE *);

    if (!real)
        real = dlsym(RTLD_NEXT, "getmntent");
    return fix(real(fp));
}

struct mntent *getmntent_r(FILE *fp, struct mntent *m, char *buf, int len)
{
    static struct mntent *(*real)(FILE *, struct mntent *, char *, int);

    if (!real)
        real = dlsym(RTLD_NEXT, "getmntent_r");
    return fix(real(fp, m, buf, len));
}

int llapi_path2fid(const char *path, struct lu_fid *fid)
{
    static int (*real)(const char *, struct lu_fid *);
    struct stat st;

    if (!fake_on()) {
        if (!real)
            real = dlsym(RTLD_NEXT, "llapi_path2fid");
        return real(path, fid);
    }
    if (!strncmp(path, mnt, strlen(mnt))) {
        const char *rest = path + strlen(mnt);

        /* (C asks for "<mount>/.lustre/fid/") */
        if (!strcmp(rest, "/.lustre") || !strcmp(rest, "/.lustre/") || !strcmp(rest, "/.lustre/fid")
            || !strcmp(rest, "/.lustre/fid/")) {
            fid->f_seq = 0x200000002ULL;
            fid->f_oid = strncmp(rest, "/.lustre/fid", 12) ? 1 : 2;
            fid->f_ver = 0;
            return 0;
        }
    }
    if (lstat(path, &st))
        return -errno;
    fid->f_seq = FAKE_SEQ;
    fid->f_oid = (unsigned int)st.st_ino;
    fid->f_ver = 0;
    return 0;
}

int llapi_fd2fid(int fd, struct lu_fid *fid)
{
    static int (*real)(int, struct lu_fid *);
    struct stat st;

    if (!fake_on()) {
        if (!real)
            real = dlsym(RTLD_NEXT, "llapi_fd2fid");
        return real(fd, fid);
    }
    if (fstat(fd, &st))
        return -errno;
    fid->f_seq = FAKE_SEQ;
    fid->f_oid = (unsigned int)st.st_ino;
    fid->f_ver = 0;
    return 0;
}

static ino_t wanted;
static char found[4096];

static int seek(const char *path, const struct stat *st, int flag, struct FTW *f)
{
    (void)flag;
    (void)f;
    if (st->st_ino == wanted) {
        snprintf(found, sizeof(found), "%s", path);
        return 1;
    }
    return 0;
}

int llapi_fid2path(const char *device, const char *fidstr, char *path, int pathlen, long long *recno,
                   int *linkno)
{
    static int (*real)(const char *, const char *, char *, int, long long *, int *);
    unsigned long long seq;
    unsigned int oid, ver;
    const char *rel;

    if (!fake_on()) {
        if (!real)
            real = dlsym(RTLD_NEXT, "llapi_fid2path");
        return real(device, fidstr, path, pathlen, recno, linkno);
    }
    if (*fidstr == '[')
        fidstr++;
    if (sscanf(fidstr, "0x%llx:0x%x:0x%x", &seq, &oid, &ver) != 3)
        return -EINVAL;
    if (seq != FAKE_SEQ)
        return -ENOENT;
    wanted = oid;
    found[0] = '\0';
    if (nftw(mnt, seek, 64, FTW_PHYS) != 1)
        return -ENOENT;
    /* relative to the mount point, as Lustre gives it */
    rel = found + strlen(mnt);
    while (*rel == '/')
        rel++;
    if ((int)strlen(rel) >= pathlen)
        return -ERANGE;
    strcpy(path, rel);
    return 0;
}
