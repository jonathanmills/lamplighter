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
 *
 * For the daemon's changelog tests (chglogtest.py), also:
 * - the mount point may be a directory inside a real mount: that mount's
 *   entry is reported as the Lustre mount of the directory, and the root
 *   filesystem's entry is hidden;
 * - $LL_FAKE_FIDMAP names a file of "<path below the mount> <FID>" lines:
 *   those entries have that FID instead (a migrated entry's new FID), and
 *   their inode FID no longer resolves; "-" keeps the inode FID. A
 *   directory's line may add "stripe=<FID>[,<FID>...]": it is a striped
 *   directory (DNE), whose entries are held by those stripe objects. As on
 *   Lustre, an entry's link EA names its stripe object as its parent (the
 *   n-th, by the length of the entry's name), and fid2path resolves a
 *   stripe FID to the directory's path, while path2fid gives its master
 *   FID;
 * - "<mount>/.lustre/fid/<FID>" paths work with lstat(), stat(), open(),
 *   readlink() and the xattr calls, and the trusted.link xattr (an entry's parent FID
 *   and name, the link EA) is made from the entry's path;
 * - $LL_FAKE_CHANGELOG names a file of changelog records, one per line,
 *       <MDT> <index> <type> <flags> t=<FID> [p=<FID> <name> [s=<FID> sp=<FID> <sname>]]
 *   (as `lfs changelog` prints them, MDT first, e.g. "MDT0000 20 MIGRT 0x0
 *   t=[...] p=[...] y s=[...] sp=[...] y"), which llapi_changelog_start()
 *   and llapi_changelog_recv() hand to the reader of that MDT, from the
 *   start record on; llapi_changelog_clear() follows Lustre's rule (a
 *   clear below the reader's last cleared record, or beyond the last
 *   record, is -EINVAL), and with $LL_FAKE_CLEARLOG each clear is logged
 *   there ("<MDT> <reader> <endrec> <thread> <rc>"); $LL_FAKE_CLEARED, a
 *   file of "<MDT device> <record>" lines, sets where the pointers start
 *   (another process using the same reader id cleared that far);
 * - an HSM import (llapi_hsm_import, lamplighter-undelete): the layout
 *   request on the new file (LL_IOC_LOV_SETSTRIPE) is accepted (EEXIST
 *   for a file with data: it has a layout already), its FID
 *   asked on the descriptor (LL_IOC_PATH2FID) is the inode's, and
 *   LL_IOC_HSM_IMPORT gives the file the archived copy's owner, mode,
 *   size (a hole) and times, and adds it to $LL_FAKE_HSM, released and
 *   archived ("<path> 0xd <archive id>");
 * - layouts: llapi_file_get_stripe() and the directory ioctl
 *   IOC_MDC_GETFILESTRIPE (a name in the directory) report no layout
 *   (-ENODATA), unless $LL_FAKE_STRIPES names a file of
 *   "<path below the mount> <layout>" lines, a layout being
 *       v1 <size> <count> <gen> [<pattern>] [obj=<ost>:<id>:<seq>:<gen> ...]
 *       v3 <size> <count> <gen> <pool> [<pattern>] [obj=...]
 *       comp <gen> @<flags> v1|v3 ... [@<flags> v1|v3 ...]
 *       magic=<hex>       (a layout of an unknown kind)
 *       err=<errno>       (the call fails with it)
 *   numbers in C syntax (0x...), "-" an empty pool name. The layouts are
 *   built with Lustre's own structures (struct lov_user_md_v1, _v3,
 *   lov_comp_md_v1), so the Rust side's offsets are checked too;
 * - project ids: with $LL_FAKE_PROJIDS, a file of "<path below the mount>
 *   <projid>|err=<errno>" lines, the FS_IOC_FSGETXATTR ioctl gives an
 *   entry its line's project id (or fails with that errno), and 0 for an
 *   entry not listed (whatever the real filesystem would say);
 * - HSM states: with $LL_FAKE_HSM, a file of "<path below the mount>
 *   <states> <archive id> [<action in progress>]" lines (numbers in C
 *   syntax: enum hsm_states flags, enum hsm_user_action) or "<path>
 *   err=<errno>", the LL_IOC_HSM_STATE_GET ioctl (llapi_hsm_state_get())
 *   gives an entry its line's state, and no state (HS_NONE, archive 0,
 *   HUA_NONE) to one not listed.
 *
 * For the usage triggers (stage 6b), the OSTs' and pools' usage:
 * - HSM requests (LL_IOC_HSM_REQUEST, llapi_hsm_request()): with
 *   $LL_FAKE_HSMREQ, each is appended to that file, one line per item:
 *       <action> archive=<id> flags=<hex> fid=<FID> extent=<offset>:<length> data='<data>'
 *   and succeeds, unless $LL_FAKE_HSMREQ_ERR names a file of "<FID>
 *   <errno>" lines: a request for that FID then fails with that errno
 *   (and is still recorded, with " -> err=<errno>");
 * - $LL_FAKE_OSTS, "<index>=<bsize>,<blocks>,<bfree>,<bavail>,<files>,
 *   <ffree>" items separated by ';': llapi_obd_statfs(LL_STATFS_LOV) on the
 *   mount point gives an OST its item's numbers, -EAGAIN for an index
 *   below the largest one that is not listed (a gap), -ENODEV past it,
 *   and "err=<errno>" in place of the numbers fails with -errno;
 * - $LL_FAKE_POOLS, "<pool>=<index>,<index>..." items separated by ';':
 *   llapi_get_poolmembers("<fsname>.<pool>") lists those OSTs, as
 *   "<fsname>-OST<index, 4 hex digits>_UUID" (-EINVAL for a pool not
 *   listed; "<pool>=<name>,..." with a name that is not a number gives
 *   that name as is, an invalid member).
 */

#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <ftw.h>
#include <mntent.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <stdarg.h>
#include <sys/stat.h>
#include <sys/xattr.h>
#include <time.h>
#include <unistd.h>
#include <sys/ioctl.h>
#include <linux/fs.h>
#include <endian.h>
#include <linux/lustre/lustre_user.h>
#include <linux/lustre/lustre_idl.h>

#define FAKE_SEQ 0x200000400ULL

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
    if (m && fake_on() && m->mnt_dir) {
        size_t n = strlen(m->mnt_dir);

        /* the mount point, or a directory inside a real mount (not /) */
        if (!strcmp(m->mnt_dir, mnt)
            || (n > 1 && !strncmp(m->mnt_dir, mnt, n) && mnt[n] == '/')) {
            m->mnt_dir = mnt;
            m->mnt_type = "lustre";
            m->mnt_fsname = fake_fsname;
        }
    }
    return m;
}

/* --- FIDs: an inode's, or the one $LL_FAKE_FIDMAP gives a path ------------- */

#define REAL(ret, name, args) \
    static ret(*real_##name) args; \
    if (!real_##name) \
        real_##name = dlsym(RTLD_NEXT, #name)

#define MAP_MAX 4096
struct fidmap {
    char rel[512];
    struct lu_fid fid;
    int has_fid;                /* (0: "-", the inode FID) */
    struct lu_fid stripes[8];
    int nstripes;
};
static struct fidmap map[MAP_MAX];
static int nmap;

static int parse_fid(const char *s, struct lu_fid *fid)
{
    unsigned long long seq;
    unsigned int oid, ver;

    if (*s == '[')
        s++;
    if (sscanf(s, "0x%llx:0x%x:0x%x", &seq, &oid, &ver) != 3)
        return -EINVAL;
    fid->f_seq = seq;
    fid->f_oid = oid;
    fid->f_ver = ver;
    return 0;
}

/* The map is read again only when its file changes: the daemon's threads
 * read it at the same time, and must never see it half loaded. */
static void load_map(void)
{
    static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
    static struct timespec loaded_mtime;
    static int loaded;
    const char *f = getenv("LL_FAKE_FIDMAP");
    char line[1200], rel[1024], fid[128];
    struct stat st;
    FILE *fp;

    if (!f)
        return;
    pthread_mutex_lock(&lock);
    if (stat(f, &st) || (loaded && st.st_mtim.tv_sec == loaded_mtime.tv_sec
                         && st.st_mtim.tv_nsec == loaded_mtime.tv_nsec)) {
        pthread_mutex_unlock(&lock);
        return;
    }
    loaded = 1;
    loaded_mtime = st.st_mtim;
    nmap = 0;
    if (!(fp = fopen(f, "r"))) {
        pthread_mutex_unlock(&lock);
        return;
    }
    while (fgets(line, sizeof(line), fp)) {
        struct fidmap *m = &map[nmap];
        char stripes[1024] = "";

        if (sscanf(line, "%1023s %127s stripe=%1023s", rel, fid, stripes) < 2)
            continue;
        if (nmap == MAP_MAX || strlen(rel) >= sizeof(m->rel)) {
            /* never answer with a partial map */
            fprintf(stderr, "fakelustre: %s: more than %d entries, or a path too long\n", f, MAP_MAX);
            abort();
        }
        memset(m, 0, sizeof(*m));
        m->has_fid = strcmp(fid, "-") != 0;
        if (m->has_fid && parse_fid(fid, &m->fid))
            continue;
        for (char *t = strtok(stripes, ","); t && m->nstripes < 8; t = strtok(NULL, ","))
            if (!parse_fid(t, &m->stripes[m->nstripes]))
                m->nstripes++;
        memcpy(m->rel, rel, strlen(rel) + 1);
        nmap++;
    }
    fclose(fp);
    pthread_mutex_unlock(&lock);
}

/* the path below the mount point ("" for the mount point), or NULL */
static const char *below(const char *path)
{
    size_t n = strlen(mnt);

    if (strncmp(path, mnt, n) || (path[n] && path[n] != '/'))
        return NULL;
    path += n;
    while (*path == '/')
        path++;
    return path;
}

static int same_fid(const struct lu_fid *a, const struct lu_fid *b)
{
    return a->f_seq == b->f_seq && a->f_oid == b->f_oid && a->f_ver == b->f_ver;
}

/* the FID of the entry at `path`, with inode `ino` */
static void fid_of(const char *path, ino_t ino, struct lu_fid *fid)
{
    const char *rel = below(path);

    load_map();
    for (int i = 0; rel && i < nmap; i++)
        if (!strcmp(map[i].rel, rel) && map[i].has_fid) {
            *fid = map[i].fid;
            return;
        }
    fid->f_seq = FAKE_SEQ;
    fid->f_oid = (unsigned int)ino;
    fid->f_ver = 0;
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

/* the path below the mount point of the entry with this FID */
static int rel_of(const struct lu_fid *fid, char *rel, size_t len)
{
    load_map();
    for (int i = 0; i < nmap; i++) {
        int hit = map[i].has_fid && same_fid(&map[i].fid, fid);

        /* a stripe object resolves to its directory's path */
        for (int k = 0; k < map[i].nstripes; k++)
            hit |= same_fid(&map[i].stripes[k], fid);
        if (hit) {
            snprintf(rel, len, "%s", map[i].rel);
            return 0;
        }
    }
    if (fid->f_seq != FAKE_SEQ)
        return -ENOENT;
    /* (the search uses `wanted` and `found`: one thread at a time) */
    static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
    char path[4096];
    int rc;

    pthread_mutex_lock(&lock);
    wanted = fid->f_oid;
    found[0] = '\0';
    rc = nftw(mnt, seek, 64, FTW_PHYS);
    snprintf(path, sizeof(path), "%s", found);
    pthread_mutex_unlock(&lock);
    if (rc != 1)
        return -ENOENT;
    const char *r = below(path);
    /* an entry with a new FID: its inode FID is gone */
    for (int i = 0; r && i < nmap; i++)
        if (!strcmp(map[i].rel, r) && map[i].has_fid)
            return -ENOENT;
    if (!r || strlen(r) >= len)
        return -ERANGE;
    strcpy(rel, r);
    return 0;
}

/* "<mount>/.lustre/fid/<FID>[/<name>...]" -> the entry's real path (in
 * buf), or the path itself; NULL with errno set if the FID is unknown */
static const char *real_path(const char *path, char *buf, size_t len)
{
    const char *rel = path && fake_on() ? below(path) : NULL;
    struct lu_fid fid;
    char r[4096];
    int rc;

    if (!rel || strncmp(rel, ".lustre/fid/", 12) || !rel[12])
        return path;
    if (parse_fid(rel + 12, &fid)) {
        errno = EINVAL;
        return NULL;
    }
    rc = rel_of(&fid, r, sizeof(r));
    if (rc) {
        errno = -rc;
        return NULL;
    }
    /* a name below the FID's directory (GET_FID's "<parent FID>/<name>") */
    const char *rest = strchr(rel + 12, '/');
    snprintf(buf, len, "%s%s%s%s", mnt, *r ? "/" : "", r, rest ? rest : "");
    return buf;
}

/* the root filesystem's entry is hidden: with check_mounted = no, C would
 * take it (the last match) for a mount point inside a real mount */
static int hidden(const struct mntent *m)
{
    return m && fake_on() && m->mnt_dir && !strcmp(m->mnt_dir, "/") && strcmp(mnt, "/");
}

struct mntent *getmntent(FILE *fp)
{
    static struct mntent *(*real)(FILE *);
    struct mntent *m;

    if (!real)
        real = dlsym(RTLD_NEXT, "getmntent");
    do
        m = real(fp);
    while (hidden(m));
    return fix(m);
}

struct mntent *getmntent_r(FILE *fp, struct mntent *m, char *buf, int len)
{
    static struct mntent *(*real)(FILE *, struct mntent *, char *, int);
    struct mntent *r;

    if (!real)
        real = dlsym(RTLD_NEXT, "getmntent_r");
    do
        r = real(fp, m, buf, len);
    while (hidden(r));
    return fix(r);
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
    fid_of(path, st.st_ino, fid);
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
    char link[64], path[4096];
    ssize_t n;

    if (fstat(fd, &st))
        return -errno;
    snprintf(link, sizeof(link), "/proc/self/fd/%d", fd);
    n = readlink(link, path, sizeof(path) - 1);
    path[n > 0 ? n : 0] = '\0';
    fid_of(path, st.st_ino, fid);
    return 0;
}

int llapi_fid2path(const char *device, const char *fidstr, char *path, int pathlen, long long *recno,
                   int *linkno)
{
    static int (*real)(const char *, const char *, char *, int, long long *, int *);
    struct lu_fid fid;

    if (!fake_on()) {
        if (!real)
            real = dlsym(RTLD_NEXT, "llapi_fid2path");
        return real(device, fidstr, path, pathlen, recno, linkno);
    }
    if (parse_fid(fidstr, &fid))
        return -EINVAL;
    /* relative to the mount point, as Lustre gives it */
    return rel_of(&fid, path, pathlen);
}

/* --- .lustre/fid paths and the link EA ---------------------------------- */

#define MAPPED(path) \
    char buf_[4096]; \
    const char *p_ = real_path(path, buf_, sizeof(buf_)); \
    if (!p_) \
        return -1

ssize_t readlink(const char *path, char *out, size_t size)
{
    REAL(ssize_t, readlink, (const char *, char *, size_t));
    MAPPED(path);
    return real_readlink(p_, out, size);
}

int lstat(const char *path, struct stat *st)
{
    REAL(int, lstat, (const char *, struct stat *));
    MAPPED(path);
    return real_lstat(p_, st);
}

int stat(const char *path, struct stat *st)
{
    REAL(int, stat, (const char *, struct stat *));
    MAPPED(path);
    return real_stat(p_, st);
}

int lstat64(const char *path, struct stat64 *st)
{
    REAL(int, lstat64, (const char *, struct stat64 *));
    MAPPED(path);
    return real_lstat64(p_, st);
}

int stat64(const char *path, struct stat64 *st)
{
    REAL(int, stat64, (const char *, struct stat64 *));
    MAPPED(path);
    return real_stat64(p_, st);
}

int open(const char *path, int flags, ...)
{
    va_list ap;
    mode_t mode;

    va_start(ap, flags);
    mode = va_arg(ap, mode_t);
    va_end(ap);
    REAL(int, open, (const char *, int, ...));
    MAPPED(path);
    return real_open(p_, flags, mode);
}

int open64(const char *path, int flags, ...)
{
    va_list ap;
    mode_t mode;

    va_start(ap, flags);
    mode = va_arg(ap, mode_t);
    va_end(ap);
    REAL(int, open64, (const char *, int, ...));
    MAPPED(path);
    return real_open64(p_, flags, mode);
}

/* the link EA of the entry at `path`: its parent's FID and its name */
static ssize_t link_ea(const char *path, void *value, size_t size)
{
    char parent[4096], *slash;
    struct link_ea_header *h;
    struct link_ea_entry *e;
    struct lu_fid pfid, be;
    struct stat st;
    const char *name;
    size_t reclen, len;

    snprintf(parent, sizeof(parent), "%s", path);
    slash = strrchr(parent, '/');
    if (!below(path) || !*below(path) || !slash)
        return -ENODATA;
    name = path + (slash - parent) + 1;
    *slash = '\0';
    if (lstat(parent, &st))
        return -errno;
    fid_of(parent, st.st_ino, &pfid);
    /* in a striped directory, the stripe object holding the entry */
    for (int i = 0; i < nmap; i++)
        if (map[i].nstripes && below(parent) && !strcmp(map[i].rel, below(parent)))
            pfid = map[i].stripes[strlen(name) % map[i].nstripes];
    reclen = sizeof(*e) + strlen(name);
    len = sizeof(*h) + reclen;
    if (size == 0)
        return len;
    if (size < len)
        return -ERANGE;
    h = value;
    h->leh_magic = LINK_EA_MAGIC;
    h->leh_reccount = 1;
    h->leh_len = len;
    h->leh_overflow_time = 0;
    h->leh_padding = 0;
    e = (struct link_ea_entry *)(h + 1);
    e->lee_reclen[0] = (reclen >> 8) & 0xff;
    e->lee_reclen[1] = reclen & 0xff;
    be.f_seq = htobe64(pfid.f_seq);
    be.f_oid = htobe32(pfid.f_oid);
    be.f_ver = htobe32(pfid.f_ver);
    memcpy(e->lee_parent_fid, &be, sizeof(be));
    memcpy(e->lee_name, name, strlen(name));
    return len;
}

ssize_t lgetxattr(const char *path, const char *name, void *value, size_t size)
{
    REAL(ssize_t, lgetxattr, (const char *, const char *, void *, size_t));
    MAPPED(path);
    if (fake_on() && !strcmp(name, XATTR_NAME_LINK)) {
        ssize_t rc = link_ea(p_, value, size);

        if (rc < 0) {
            errno = -rc;
            return -1;
        }
        return rc;
    }
    return real_lgetxattr(p_, name, value, size);
}

ssize_t getxattr(const char *path, const char *name, void *value, size_t size)
{
    REAL(ssize_t, getxattr, (const char *, const char *, void *, size_t));
    MAPPED(path);
    if (fake_on() && !strcmp(name, XATTR_NAME_LINK)) {
        ssize_t rc = link_ea(p_, value, size);

        if (rc < 0) {
            errno = -rc;
            return -1;
        }
        return rc;
    }
    return real_getxattr(p_, name, value, size);
}

/* --- layouts, from $LL_FAKE_STRIPES ------------------------------------- */

#define LUM_MAX (sizeof(struct lov_user_md_v3) + 2000 * sizeof(struct lov_user_ost_data_v1))

/* one plain layout (v1 or v3) from the tokens at *t, written at `out`;
 * its size, or -1 */
static ssize_t plain_layout(char ***t, char *out, size_t room)
{
    char **tok = *t;
    int v3 = !strcmp(tok[0], "v3");
    size_t head = v3 ? sizeof(struct lov_user_md_v3) : sizeof(struct lov_user_md_v1);
    struct lov_user_md_v1 *l1 = (void *)out;
    struct lov_user_md_v3 *l3 = (void *)out;
    struct lov_user_ost_data_v1 *objs;
    int n = 0;

    if (strcmp(tok[0], "v1") && !v3)
        return -1;
    if (!tok[1] || !tok[2] || !tok[3] || (v3 && !tok[4]) || room < head)
        return -1;
    memset(out, 0, head);
    l1->lmm_magic = v3 ? LOV_USER_MAGIC_V3 : LOV_USER_MAGIC_V1;
    l1->lmm_stripe_size = strtoul(tok[1], NULL, 0);
    l1->lmm_stripe_count = strtoul(tok[2], NULL, 0);
    l1->lmm_layout_gen = strtoul(tok[3], NULL, 0);
    l1->lmm_pattern = LOV_PATTERN_RAID0;
    tok += 4;
    if (v3) {
        if (strcmp(tok[0], "-"))
            strncpy(l3->lmm_pool_name, tok[0], sizeof(l3->lmm_pool_name));
        tok++;
    }
    objs = v3 ? l3->lmm_objects : l1->lmm_objects;
    if (*tok && **tok != '@' && strncmp(*tok, "obj=", 4)) {
        l1->lmm_pattern = strtoul(*tok, NULL, 0);
        tok++;
    }
    for (; *tok && !strncmp(*tok, "obj=", 4); tok++, n++) {
        unsigned long long id, seq;
        unsigned int ost, gen;

        if (head + (n + 1) * sizeof(*objs) > room)
            return -1;
        if (sscanf(*tok + 4, "%i:%lli:%lli:%i", &ost, &id, &seq, &gen) != 4)
            return -1;
        memset(&objs[n], 0, sizeof(objs[n]));
        objs[n].l_ost_idx = ost;
        objs[n].l_ost_gen = gen;
        objs[n].l_ost_oi.oi.oi_id = id;
        objs[n].l_ost_oi.oi.oi_seq = seq;
    }
    *t = tok;
    return head + n * sizeof(*objs);
}

/* the layout of `path` in `out` (LUM_MAX bytes): 0, -errno, or 1 when the
 * stand-in has nothing to say about it (not below the mount point) */
static int fake_layout(const char *path, void *out)
{
    const char *f = getenv("LL_FAKE_STRIPES");
    const char *rel;
    char buf[4096], line[8192];
    FILE *fp;
    int rc = -ENODATA;

    if (!(path = real_path(path, buf, sizeof(buf))))
        return -errno;
    if (!(rel = below(path)))
        return 1;
    if (!f || !(fp = fopen(f, "r")))
        return -ENODATA;
    while (fgets(line, sizeof(line), fp)) {
        char *tok[512], **t, *save = NULL;
        int n = 0;

        for (char *w = strtok_r(line, " \t\n", &save); w && n < 511; w = strtok_r(NULL, " \t\n", &save))
            tok[n++] = w;
        tok[n] = NULL;
        if (n < 2 || strcmp(tok[0], rel))
            continue;
        t = tok + 1;
        memset(out, 0, LUM_MAX);
        if (!strncmp(*t, "err=", 4)) {
            rc = -atoi(*t + 4);
        } else if (!strncmp(*t, "magic=", 6)) {
            *(uint32_t *)out = strtoul(*t + 6, NULL, 16);
            rc = 0;
        } else if (!strcmp(*t, "comp") && t[1]) {
            struct lov_comp_md_v1 *lcm = out;
            int count = 0;
            size_t at;

            for (char **c = t + 2; *c; c++)
                count += **c == '@';
            lcm->lcm_magic = LOV_USER_MAGIC_COMP_V1;
            lcm->lcm_layout_gen = strtoul(t[1], NULL, 0);
            lcm->lcm_entry_count = count;
            at = sizeof(*lcm) + count * sizeof(lcm->lcm_entries[0]);
            t += 2;
            rc = 0;
            for (int i = 0; i < count && rc == 0; i++) {
                ssize_t len;

                lcm->lcm_entries[i].lcme_id = i + 1;
                lcm->lcm_entries[i].lcme_flags = strtoul(*t + 1, NULL, 0);
                t++;
                len = *t ? plain_layout(&t, (char *)out + at, LUM_MAX - at) : -1;
                if (len < 0) {
                    rc = -EINVAL;
                    break;
                }
                lcm->lcm_entries[i].lcme_offset = at;
                lcm->lcm_entries[i].lcme_size = len;
                at += len;
            }
            lcm->lcm_size = at;
        } else {
            rc = plain_layout(&t, out, LUM_MAX) < 0 ? -EINVAL : 0;
        }
        break;
    }
    fclose(fp);
    return rc;
}

int llapi_file_get_stripe(const char *path, struct lov_user_md *lum)
{
    REAL(int, llapi_file_get_stripe, (const char *, struct lov_user_md *));
    int rc;

    if (!fake_on())
        return real_llapi_file_get_stripe(path, lum);
    rc = fake_layout(path, lum);
    return rc == 1 ? -ENODATA : rc;
}

/* FS_IOC_FSGETXATTR: the project id $LL_FAKE_PROJIDS gives (1: not below
 * the mount point) */
static int fake_projid(int fd, struct fsxattr *fsx)
{
    const char *f = getenv("LL_FAKE_PROJIDS");
    char link[64], path[4096], line[8192];
    const char *rel;
    ssize_t n;
    FILE *fp;
    int rc = 0;

    snprintf(link, sizeof(link), "/proc/self/fd/%d", fd);
    n = readlink(link, path, sizeof(path) - 1);
    if (n <= 0)
        return 1;
    path[n] = '\0';
    if (!(rel = below(path)))
        return 1;
    memset(fsx, 0, sizeof(*fsx));
    if (!(fp = fopen(f, "r")))
        return -errno;
    while (fgets(line, sizeof(line), fp)) {
        char p[4096], v[64];

        if (sscanf(line, "%4095s %63s", p, v) != 2 || strcmp(p, rel))
            continue;
        if (!strncmp(v, "err=", 4))
            rc = -atoi(v + 4);
        else
            fsx->fsx_projid = strtoul(v, NULL, 0);
        break;
    }
    fclose(fp);
    return rc;
}

/* LL_IOC_HSM_STATE_GET, from $LL_FAKE_HSM (1: not below the mount point).
 * The ioctl, not llapi_hsm_state_get(): the C engine dlopen()s its modules
 * with RTLD_DEEPBIND, so lhsm's call goes to liblustreapi directly, which
 * then opens the entry and asks this ioctl (through the preloaded open()
 * and ioctl()) */
static int fake_hsm(int fd, struct hsm_user_state *hus)
{
    const char *f = getenv("LL_FAKE_HSM");
    char link[64], path[4096], line[8192];
    const char *rel;
    ssize_t len;
    FILE *fp;
    int rc = 0;

    snprintf(link, sizeof(link), "/proc/self/fd/%d", fd);
    len = readlink(link, path, sizeof(path) - 1);
    if (len <= 0)
        return 1;
    path[len] = '\0';
    if (!(rel = below(path)))
        return 1;
    memset(hus, 0, sizeof(*hus));
    hus->hus_in_progress_action = HUA_NONE;
    if (!(fp = fopen(f, "r")))
        return -errno;
    while (fgets(line, sizeof(line), fp)) {
        char p[4096], a[64], b[64], c[64];
        int n = sscanf(line, "%4095s %63s %63s %63s", p, a, b, c);

        if (n < 2 || strcmp(p, rel))
            continue;
        if (!strncmp(a, "err=", 4)) {
            rc = -atoi(a + 4);
            break;
        }
        hus->hus_states = strtoul(a, NULL, 0);
        if (n >= 3)
            hus->hus_archive_id = strtoul(b, NULL, 0);
        if (n >= 4)
            hus->hus_in_progress_action = strtoul(c, NULL, 0);
        break;
    }
    fclose(fp);
    return rc;
}

/* LL_IOC_HSM_REQUEST: recorded in $LL_FAKE_HSMREQ (see above) */
static int fake_hsm_request(const struct hsm_user_request *hur)
{
    const char *f = getenv("LL_FAKE_HSMREQ"), *ef = getenv("LL_FAKE_HSMREQ_ERR");
    const char *data = (const char *)&hur->hur_user_item[hur->hur_request.hr_itemcount];
    int rc = 0;
    FILE *fp;
    __u32 i;

    for (i = 0; i < hur->hur_request.hr_itemcount; i++) {
        const struct hsm_user_item *it = &hur->hur_user_item[i];
        char fid[64], line[256];
        int err = 0;

        snprintf(fid, sizeof(fid), DFID_NOBRACE, PFID(&it->hui_fid));
        if (ef && (fp = fopen(ef, "r"))) {
            while (fgets(line, sizeof(line), fp)) {
                char lf[64];
                int e;

                if (sscanf(line, "%63s %d", lf, &e) == 2 && !strcmp(lf, fid))
                    err = e;
            }
            fclose(fp);
        }
        if (!(fp = fopen(f, "a")))
            return -errno;
        fprintf(fp, "%s archive=%u flags=%#llx fid=%s extent=%llu:%lld data='%.*s'%s",
                hsm_user_action2name(hur->hur_request.hr_action), hur->hur_request.hr_archive_id,
                (unsigned long long)hur->hur_request.hr_flags, fid,
                (unsigned long long)it->hui_extent.offset, (long long)it->hui_extent.length,
                (int)(hur->hur_request.hr_data_len ? hur->hur_request.hr_data_len - 1 : 0), data,
                err ? "" : "\n");
        if (err)
            fprintf(fp, " -> err=%d\n", err);
        fclose(fp);
        if (err)
            rc = -err;
    }
    return rc;
}

/* the path below the mount point of an open descriptor (NULL: not below) */
static const char *fd_rel(int fd, char *path, size_t len)
{
    char link[64];
    ssize_t n;

    snprintf(link, sizeof(link), "/proc/self/fd/%d", fd);
    n = readlink(link, path, len - 1);
    if (n <= 0)
        return NULL;
    path[n] = '\0';
    return below(path);
}

/* LL_IOC_HSM_IMPORT: the archived copy's attributes on the new file, and
 * its state in $LL_FAKE_HSM (released, archived) */
static int fake_hsm_import(int fd, const char *rel, const struct hsm_user_import *hui)
{
    const char *f = getenv("LL_FAKE_HSM");
    struct timespec ts[2] = { { (time_t)hui->hui_atime, hui->hui_atime_ns },
                              { (time_t)hui->hui_mtime, hui->hui_mtime_ns } };
    FILE *fp;

    if (fchown(fd, hui->hui_uid, hui->hui_gid) || fchmod(fd, hui->hui_mode & 07777)
        || ftruncate(fd, hui->hui_size) || futimens(fd, ts))
        return -errno;
    if (f && (fp = fopen(f, "a"))) {
        fprintf(fp, "%s 0xd %u\n", rel, hui->hui_archive_id);
        fclose(fp);
    }
    return 0;
}

/* IOC_MDC_GETFILESTRIPE on a directory: the layout of the name in the
 * buffer */
int ioctl(int fd, unsigned long req, ...)
{
    REAL(int, ioctl, (int, unsigned long, ...));
    va_list ap;
    void *arg;

    va_start(ap, req);
    arg = va_arg(ap, void *);
    va_end(ap);
    if (fake_on() && req == LL_IOC_HSM_REQUEST && arg && getenv("LL_FAKE_HSMREQ")) {
        int rc = fake_hsm_request(arg);

        if (rc < 0) {
            errno = -rc;
            return -1;
        }
        return 0;
    }
    if (fake_on() && req == LL_IOC_HSM_STATE_GET && arg && getenv("LL_FAKE_HSM")) {
        int rc = fake_hsm(fd, arg);

        if (rc != 1) {
            if (rc < 0) {
                errno = -rc;
                return -1;
            }
            return 0;
        }
    }
    if (fake_on() && req == FS_IOC_FSGETXATTR && arg && getenv("LL_FAKE_PROJIDS")) {
        int rc = fake_projid(fd, arg);

        if (rc != 1) {
            if (rc < 0) {
                errno = -rc;
                return -1;
            }
            return 0;
        }
    }
    if (fake_on() && arg && (req == LL_IOC_LOV_SETSTRIPE || req == LL_IOC_PATH2FID || req == LL_IOC_HSM_IMPORT)) {
        char path[4096];
        const char *rel = fd_rel(fd, path, sizeof(path));
        struct stat st;
        int rc;

        if (rel) {
            if (req == LL_IOC_LOV_SETSTRIPE) {
                /* (a file with data has its layout already) */
                if (fstat(fd, &st) == 0 && st.st_size > 0) {
                    errno = EEXIST;
                    return -1;
                }
                return 0;
            }
            if (req == LL_IOC_PATH2FID) {
                if (fstat(fd, &st))
                    return -1;
                fid_of(path, st.st_ino, arg);
                return 0;
            }
            rc = fake_hsm_import(fd, rel, arg);
            if (rc < 0) {
                errno = -rc;
                return -1;
            }
            return 0;
        }
    }
    if (fake_on() && req == IOC_MDC_GETFILESTRIPE && arg) {
        char link[64], dir[4096], path[8192];
        ssize_t n;
        int rc;

        snprintf(link, sizeof(link), "/proc/self/fd/%d", fd);
        n = readlink(link, dir, sizeof(dir) - 1);
        if (n > 0) {
            dir[n] = '\0';
            snprintf(path, sizeof(path), "%s/%s", dir, (char *)arg);
            rc = fake_layout(path, arg);
            if (rc != 1) {
                if (rc < 0) {
                    errno = -rc;
                    return -1;
                }
                return 0;
            }
        }
    }
    return real_ioctl(fd, req, arg);
}

/* --- changelogs, from $LL_FAKE_CHANGELOG --------------------------------- */

static const char *const cl_types[] = {
    "MARK", "CREAT", "MKDIR", "HLINK", "SLINK", "MKNOD", "UNLNK", "RMDIR", "RENME", "RNMTO", "OPEN",
    "CLOSE", "LYOUT", "TRUNC", "SATTR", "XATTR", "HSM", "MTIME", "CTIME", "ATIME", "MIGRT", "FLRW",
    "RESYNC", "GXATR", "NOPEN",
};

struct cl_reader {
    FILE *fp;
    char mdt[64];
    long long start;
};

int llapi_changelog_start(void **priv, enum changelog_send_flag flags, const char *device, long long startrec)
{
    REAL(int, llapi_changelog_start, (void **, enum changelog_send_flag, const char *, long long));
    const char *f = getenv("LL_FAKE_CHANGELOG");
    const char *dash = strrchr(device, '-');
    struct cl_reader *r;

    if (!fake_on() || !f)
        return real_llapi_changelog_start(priv, flags, device, startrec);
    r = calloc(1, sizeof(*r));
    if (!r || !(r->fp = fopen(f, "r"))) {
        free(r);
        return -errno;
    }
    snprintf(r->mdt, sizeof(r->mdt), "%s", dash ? dash + 1 : device);
    r->start = startrec;
    *priv = r;
    return 0;
}

int llapi_changelog_fini(void **priv)
{
    REAL(int, llapi_changelog_fini, (void **));
    struct cl_reader *r = *priv;

    if (!fake_on() || !getenv("LL_FAKE_CHANGELOG"))
        return real_llapi_changelog_fini(priv);
    fclose(r->fp);
    free(r);
    *priv = NULL;
    return 0;
}

int llapi_changelog_recv(void *priv, struct changelog_rec **rech)
{
    REAL(int, llapi_changelog_recv, (void *, struct changelog_rec **));
    struct cl_reader *r = priv;
    char line[4096], mdt[64], type[32], t[128], p[128], name[1024], s[128], sp[128], sname[1024];
    long long index;
    unsigned int flags;

    if (!fake_on() || !getenv("LL_FAKE_CHANGELOG"))
        return real_llapi_changelog_recv(priv, rech);
    while (fgets(line, sizeof(line), r->fp)) {
        struct changelog_rec *rec;
        struct lu_fid tfid, pfid, sfid, spfid;
        int n, ty = -1, rename;
        size_t namelen;

        n = sscanf(line, "%63s %lld %31s 0x%x t=%127s p=%127s %1023s s=%127s sp=%127s %1023s", mdt, &index, type,
                   &flags, t, p, name, s, sp, sname);
        if (n < 5 || n == 6 || strcmp(mdt, r->mdt) || index < r->start)
            continue;
        if (n == 5) {           /* no parent and name (SATTR, CLOSE...) */
            strcpy(p, "[0x0:0x0:0x0]");
            name[0] = '\0';
        }
        for (size_t i = 0; i < sizeof(cl_types) / sizeof(cl_types[0]); i++)
            if (!strcmp(cl_types[i], type))
                ty = i;
        if (ty < 0 || parse_fid(t, &tfid) || parse_fid(p, &pfid))
            return -EINVAL;
        rename = n == 10;
        if (rename && (parse_fid(s, &sfid) || parse_fid(sp, &spfid)))
            return -EINVAL;
        namelen = strlen(name) + (rename ? 1 + strlen(sname) : 0);
        flags = (flags & CLF_FLAGMASK) | CLF_VERSION | (rename ? CLF_RENAME : 0);
        rec = calloc(1, changelog_rec_offset(flags, CLFE_INVALID) + namelen + 1);
        if (!rec)
            return -ENOMEM;
        rec->cr_namelen = namelen;
        rec->cr_flags = flags;
        rec->cr_type = ty;
        rec->cr_index = index;
        rec->cr_time = (unsigned long long)time(NULL) << 30;
        rec->cr_tfid = tfid;
        rec->cr_pfid = pfid;
        if (rename) {
            struct changelog_ext_rename *rnm = changelog_rec_rename(rec);

            rnm->cr_sfid = sfid;
            rnm->cr_spfid = spfid;
        }
        strcpy(changelog_rec_name(rec), name);
        if (rename)
            strcpy(changelog_rec_name(rec) + strlen(name) + 1, sname);
        *rech = rec;
        r->start = index + 1;
        return 0;
    }
    return 1;
}

int llapi_changelog_free(struct changelog_rec **rech)
{
    REAL(int, llapi_changelog_free, (struct changelog_rec **));
    if (!fake_on() || !getenv("LL_FAKE_CHANGELOG"))
        return real_llapi_changelog_free(rech);
    free(*rech);
    *rech = NULL;
    return 0;
}

/* the last record cleared, per MDT (one reader id per MDT here) */
static struct {
    char mdt[64];
    long long cleared;
} clears[16];

int llapi_changelog_clear(const char *mdtname, const char *idstr, long long endrec)
{
    REAL(int, llapi_changelog_clear, (const char *, const char *, long long));
    static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
    const char *log = getenv("LL_FAKE_CLEARLOG");
    int rc = 0, i;

    if (!fake_on() || !getenv("LL_FAKE_CHANGELOG"))
        return real_llapi_changelog_clear(mdtname, idstr, endrec);
    pthread_mutex_lock(&lock);
    static int started;
    if (!started && getenv("LL_FAKE_CLEARED")) {
        FILE *fp = fopen(getenv("LL_FAKE_CLEARED"), "r");
        char m[64];
        long long rec;

        for (i = 0; fp && i < 16 && fscanf(fp, "%63s %lld", m, &rec) == 2; i++) {
            snprintf(clears[i].mdt, sizeof(clears[i].mdt), "%s", m);
            clears[i].cleared = rec;
        }
        if (fp)
            fclose(fp);
    }
    started = 1;
    for (i = 0; i < 16 && clears[i].mdt[0] && strcmp(clears[i].mdt, mdtname); i++)
        ;
    if (i < 16) {
        if (!clears[i].mdt[0])
            snprintf(clears[i].mdt, sizeof(clears[i].mdt), "%s", mdtname);
        /* mdd_changelog_clear_cb: "request < endrec" */
        if (endrec < clears[i].cleared)
            rc = -EINVAL;
        else
            clears[i].cleared = endrec;
    }
    if (log) {
        FILE *fp = fopen(log, "a");

        if (fp) {
            fprintf(fp, "%s %s %lld %ld %d\n", mdtname, idstr, endrec, (long)gettid(), rc);
            fclose(fp);
        }
    }
    pthread_mutex_unlock(&lock);
    return rc;
}

/* --- the OSTs' and pools' usage (stage 6b) ------------------------------- */

/* the item of $LL_FAKE_OSTS for an OST index: 0 found (numbers in *st),
 * -ENODEV past the last index, -EAGAIN for a gap, -errno for "err=" */
static int fake_ost(unsigned int index, struct obd_statfs *st)
{
    const char *v = getenv("LL_FAKE_OSTS");
    unsigned int max = 0;
    int any = 0;
    char buf[4096], *save = NULL, *item;

    snprintf(buf, sizeof(buf), "%s", v ? v : "");
    for (item = strtok_r(buf, ";", &save); item; item = strtok_r(NULL, ";", &save)) {
        unsigned int i;
        char rest[4000];
        unsigned long long bsize, blocks, bfree, bavail, files, ffree;
        int e;

        if (sscanf(item, "%u=%3999s", &i, rest) != 2)
            continue;
        if (!any || i > max)
            max = i;
        any = 1;
        if (i != index)
            continue;
        if (sscanf(rest, "err=%d", &e) == 1)
            return -e;
        if (sscanf(rest, "%llu,%llu,%llu,%llu,%llu,%llu", &bsize, &blocks, &bfree, &bavail, &files, &ffree) != 6)
            return -EINVAL;
        memset(st, 0, sizeof(*st));
        st->os_bsize = bsize;
        st->os_blocks = blocks;
        st->os_bfree = bfree;
        st->os_bavail = bavail;
        st->os_files = files;
        st->os_ffree = ffree;
        return 0;
    }
    return (any && index < max) ? -EAGAIN : -ENODEV;
}

int llapi_obd_statfs(char *path, __u32 type, __u32 index, struct obd_statfs *stat_buf,
                     struct obd_uuid *uuid_buf)
{
    static int (*real)(char *, __u32, __u32, struct obd_statfs *, struct obd_uuid *);

    if (fake_on() && getenv("LL_FAKE_OSTS") && type == LL_STATFS_LOV) {
        int rc = fake_ost(index, stat_buf);

        if (rc == 0 && uuid_buf)
            snprintf(uuid_buf->uuid, sizeof(uuid_buf->uuid), "%.24s-OST%04x_UUID", fsname, index);
        return rc;
    }
    if (real == NULL)
        real = dlsym(RTLD_NEXT, "llapi_obd_statfs");
    return real(path, type, index, stat_buf, uuid_buf);
}

int llapi_get_poolmembers(const char *poolname, char **members, int list_size, char *buffer, int buffer_size)
{
    static int (*real)(const char *, char **, int, char *, int);
    const char *v = getenv("LL_FAKE_POOLS");

    if (fake_on() && v) {
        char buf[4096], *save = NULL, *item;
        size_t fl = strlen(fsname);

        snprintf(buf, sizeof(buf), "%s", v);
        if (strncmp(poolname, fsname, fl) || poolname[fl] != '.')
            return -EINVAL;
        for (item = strtok_r(buf, ";", &save); item; item = strtok_r(NULL, ";", &save)) {
            char *eq = strchr(item, '=');
            char *save2 = NULL, *m;
            int n = 0, used = 0;

            if (eq == NULL)
                continue;
            *eq = '\0';
            if (strcmp(item, poolname + fl + 1))
                continue;
            for (m = strtok_r(eq + 1, ",", &save2); m; m = strtok_r(NULL, ",", &save2)) {
                char *end;
                unsigned long idx = strtoul(m, &end, 10);
                int len;

                if (n >= list_size)
                    return -EOVERFLOW;
                if (*end == '\0' && end != m)
                    len = snprintf(buffer + used, buffer_size - used, "%s-OST%04lx_UUID", fsname, idx);
                else
                    len = snprintf(buffer + used, buffer_size - used, "%s", m);
                if (len < 0 || used + len + 1 > buffer_size)
                    return -EOVERFLOW;
                members[n++] = buffer + used;
                used += len + 1;
            }
            return n;
        }
        return -EINVAL;
    }
    if (real == NULL)
        real = dlsym(RTLD_NEXT, "llapi_get_poolmembers");
    return real(poolname, members, list_size, buffer, buffer_size);
}
