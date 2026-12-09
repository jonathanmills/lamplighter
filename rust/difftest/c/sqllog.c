/*
 * SPDX-License-Identifier: CECILL-C
 * Copyright (C) 2026 Jonathan Mills
 *
 * sqllog: an LD_PRELOAD shim on libmariadb's mysql_real_query that
 * appends every query to the file named by $LL_SQL_LOG, one per line
 * (newlines escaped), then runs it. The C tools and the Rust ones both
 * call libmariadb, so the side-by-side tests of stage 2b can compare the
 * SQL each side sends (doc/RUST-PLAN.md).
 *
 * With $LL_FAKE_TIME set, time() returns that number of seconds (it also
 * stands for the clock in queries and in-memory time conditions, so both
 * sides of a comparison see the same second: lux-find's -mtime and the
 * like, stage 3). "<seconds>+" starts the clock at that second and lets
 * it run with the real one from the process's first time() call: C's
 * rh_sleep() waits until time() has moved, so a frozen clock never ends
 * a policy run's wait for its queue (stage 6c).
 *
 * With $LL_SLOW_DIR set (a directory's path), the first reading of that
 * directory (syscall(SYS_getdents64), as both scanners read) waits
 * $LL_SLOW_SECS seconds first: a scan thread that hangs, for the scan's
 * hang checks (stage 5d).
 *
 * With $LL_FAKE_STATFS set to "<path>=<bsize>,<blocks>,<bfree>,<bavail>,
 * <files>,<ffree>", statfs() and statfs64() on that path or below it
 * report those numbers: a filesystem's usage, the same for both sides, for
 * the usage triggers (stage 6b). "@<file>|<spec>" reads that text from the
 * file at each call, and is <spec> while the file does not exist (a usage
 * that changes while a daemon runs).
 */

#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <time.h>
#include <limits.h>
#include <stdarg.h>
#include <string.h>
#include <unistd.h>
#include <sys/syscall.h>
#include <sys/vfs.h>

typedef struct st_mysql MYSQL;

int mysql_real_query(MYSQL *mysql, const char *q, unsigned long length)
{
    static int (*real)(MYSQL *, const char *, unsigned long);
    const char *path = getenv("LL_SQL_LOG");
    unsigned long i;

    if (real == NULL)
        real = (int (*)(MYSQL *, const char *, unsigned long))
            dlsym(RTLD_NEXT, "mysql_real_query");
    if (path != NULL) {
        FILE *f = fopen(path, "a");

        if (f != NULL) {
            for (i = 0; i < length; i++) {
                if (q[i] == '\n')
                    fputs("\\n", f);
                else if (q[i] == '\\')
                    fputs("\\\\", f);
                else
                    fputc(q[i], f);
            }
            fputc('\n', f);
            fclose(f);
        }
    }
    return real(mysql, q, length);
}

/* With $LL_TIME_OFFSET_FILE set (and no $LL_FAKE_TIME), time() runs on the
 * real clock plus the number of seconds that file holds, read again
 * whenever the file changes (its change time, to the nanosecond): the
 * side-by-side tests move a running engine's clock forward (its check of
 * the log file names every 300 s of time()), and the next time() sees it. */
static time_t time_offset(void)
{
    static struct timespec seen;
    static time_t offset;
    const char *path = getenv("LL_TIME_OFFSET_FILE");
    struct stat st;
    FILE *f;
    long long v;

    if (path == NULL || stat(path, &st) != 0)
        return offset;
    if (st.st_ctim.tv_sec != seen.tv_sec || st.st_ctim.tv_nsec != seen.tv_nsec) {
        seen = st.st_ctim;
        f = fopen(path, "r");
        if (f != NULL) {
            if (fscanf(f, "%lld", &v) == 1)
                offset = (time_t)v;
            fclose(f);
        }
    }
    return offset;
}

time_t time(time_t *t)
{
    static time_t (*real)(time_t *);
    const char *fake = getenv("LL_FAKE_TIME");
    time_t now;

    if (fake != NULL) {
        char *end;

        now = (time_t)strtoll(fake, &end, 10);
        if (*end == '+') {
            static long long start;
            struct timespec ts;
            long long zero = 0;

            clock_gettime(CLOCK_MONOTONIC, &ts);
            __atomic_compare_exchange_n(&start, &zero, (long long)ts.tv_sec + 1, 0,
                                        __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST);
            now += (long long)ts.tv_sec + 1 - __atomic_load_n(&start, __ATOMIC_SEQ_CST);
        }
        if (t != NULL)
            *t = now;
        return now;
    }
    if (real == NULL)
        real = (time_t (*)(time_t *))dlsym(RTLD_NEXT, "time");
    now = real(NULL);
    now += time_offset();
    if (t != NULL)
        *t = now;
    return now;
}

/*
 * With $LL_SYSLOG set, syslog() and friends append to that file instead of
 * sending to the system's log: one line per message, "<priority> ident:
 * message" (the ident from openlog, its LOG_PID option shown as "[pid]"),
 * so the side-by-side tests can compare what each side sends to syslog.
 */
#include <stdarg.h>
#include <syslog.h>

static const char *syslog_ident = "";
static int syslog_option;

void openlog(const char *ident, int option, int facility)
{
    static void (*real)(const char *, int, int);

    syslog_ident = ident ? ident : "";
    syslog_option = option;
    if (getenv("LL_SYSLOG") != NULL)
        return;
    if (real == NULL)
        real = (void (*)(const char *, int, int))dlsym(RTLD_NEXT, "openlog");
    real(ident, option, facility);
}

static void fake_vsyslog(const char *path, int priority, const char *format, va_list ap)
{
    FILE *f = fopen(path, "a");

    if (f == NULL)
        return;
    fprintf(f, "<%d> %s%s: ", priority, syslog_ident, (syslog_option & LOG_PID) ? "[pid]" : "");
    vfprintf(f, format, ap);
    fputc('\n', f);
    fclose(f);
}

void vsyslog(int priority, const char *format, va_list ap)
{
    static void (*real)(int, const char *, va_list);
    const char *path = getenv("LL_SYSLOG");

    if (path != NULL) {
        fake_vsyslog(path, priority, format, ap);
        return;
    }
    if (real == NULL)
        real = (void (*)(int, const char *, va_list))dlsym(RTLD_NEXT, "vsyslog");
    real(priority, format, ap);
}

void syslog(int priority, const char *format, ...)
{
    va_list ap;

    va_start(ap, format);
    vsyslog(priority, format, ap);
    va_end(ap);
}

void __vsyslog_chk(int priority, int flag, const char *format, va_list ap)
{
    (void)flag;
    vsyslog(priority, format, ap);
}

void __syslog_chk(int priority, int flag, const char *format, ...)
{
    va_list ap;

    (void)flag;
    va_start(ap, format);
    vsyslog(priority, format, ap);
    va_end(ap);
}

/* syscall(2): a slow first reading of $LL_SLOW_DIR (see above) */
long syscall(long number, ...)
{
    static long (*real)(long, ...);
    static int slowed;
    long a[6];
    va_list ap;
    int i;

    if (real == NULL)
        real = (long (*)(long, ...))dlsym(RTLD_NEXT, "syscall");
    va_start(ap, number);
    for (i = 0; i < 6; i++)
        a[i] = va_arg(ap, long);
    va_end(ap);
    if (number == SYS_getdents64 && getenv("LL_SLOW_DIR") && !__atomic_exchange_n(&slowed, 1, __ATOMIC_SEQ_CST)) {
        char link[64], dir[PATH_MAX];
        ssize_t n;

        snprintf(link, sizeof(link), "/proc/self/fd/%d", (int)a[0]);
        n = readlink(link, dir, sizeof(dir) - 1);
        if (n > 0) {
            dir[n] = '\0';
            if (!strcmp(dir, getenv("LL_SLOW_DIR")))
                sleep(atoi(getenv("LL_SLOW_SECS") ? getenv("LL_SLOW_SECS") : "5"));
            else
                slowed = 0;
        } else {
            slowed = 0;
        }
    }
    return real(number, a[0], a[1], a[2], a[3], a[4], a[5]);
}

/* $LL_FAKE_STATFS: fixed usage numbers for a path and what is below it */
static int fake_statfs(const char *path, struct statfs *buf)
{
    const char *v = getenv("LL_FAKE_STATFS");
    char spec[4096];
    const char *eq;
    size_t n;
    unsigned long long bsize, blocks, bfree, bavail, files, ffree;

    if (v != NULL && v[0] == '@') {
        const char *bar = strchr(v, '|');
        char file[4096];
        FILE *f;
        size_t n;

        snprintf(file, sizeof(file), "%.*s", (int)(bar ? bar - v - 1 : (long)strlen(v) - 1), v + 1);
        f = fopen(file, "r");
        if (f == NULL) {
            if (bar == NULL)
                return 0;
            v = bar + 1;
        } else {
            n = fread(spec, 1, sizeof(spec) - 1, f);
            fclose(f);
            spec[n] = '\0';
            /* (a final newline is not part of the numbers) */
            if (n > 0 && spec[n - 1] == '\n')
                spec[n - 1] = '\0';
            v = spec;
        }
    }
    if (v == NULL || (eq = strchr(v, '=')) == NULL)
        return 0;
    n = eq - v;
    if (strncmp(path, v, n) != 0 || (path[n] != '\0' && path[n] != '/'))
        return 0;
    if (sscanf(eq + 1, "%llu,%llu,%llu,%llu,%llu,%llu", &bsize, &blocks, &bfree, &bavail, &files, &ffree) != 6)
        return 0;
    memset(buf, 0, sizeof(*buf));
    buf->f_type = 0xEF53;
    buf->f_bsize = bsize;
    buf->f_frsize = bsize;
    buf->f_blocks = blocks;
    buf->f_bfree = bfree;
    buf->f_bavail = bavail;
    buf->f_files = files;
    buf->f_ffree = ffree;
    buf->f_namelen = 255;
    return 1;
}

int statfs(const char *path, struct statfs *buf)
{
    static int (*real)(const char *, struct statfs *);

    if (fake_statfs(path, buf))
        return 0;
    if (real == NULL)
        real = (int (*)(const char *, struct statfs *))dlsym(RTLD_NEXT, "statfs");
    return real(path, buf);
}

/* (the same layout as struct statfs on 64-bit Linux) */
int statfs64(const char *path, struct statfs64 *buf)
{
    static int (*real)(const char *, struct statfs64 *);

    if (fake_statfs(path, (struct statfs *)buf))
        return 0;
    if (real == NULL)
        real = (int (*)(const char *, struct statfs64 *))dlsym(RTLD_NEXT, "statfs64");
    return real(path, buf);
}

/*
 * With $LL_TRIPWIRE set to a directory (the test tree), any call that
 * would change something below it (remove, rename, link, create, change a
 * mode, owner, times or extended attribute, truncate, open for writing)
 * prints "TRIPWIRE: <call> <path>" on stderr and aborts the process: a dry
 * run must change nothing in the filesystem (stage 6c). Paths relative to
 * a directory descriptor are resolved through /proc/self/fd.
 *
 * With $LL_TRIPWIRE_ALLOW also set to a directory, changes strictly below
 * it (never to that directory itself) are let through: the test-node kit's
 * sandbox (rust/nodekit, stage 6h), where real actions run while the rest
 * of the filesystem stays under the tripwire. A path with a ".."
 * component is never let through.
 */
#include <fcntl.h>
#include <sys/types.h>
#include <sys/time.h>

/* 1 when path is t or below it (strictly below, with `strict`) */
static int below_dir(const char *path, const char *t, int strict)
{
    size_t n = strlen(t);

    while (n > 1 && t[n - 1] == '/')
        n--;
    if (strncmp(path, t, n) != 0)
        return 0;
    return path[n] == '/' || (!strict && path[n] == '\0');
}

static int has_dotdot(const char *path)
{
    const char *p = path;

    while ((p = strstr(p, "..")) != NULL) {
        if ((p == path || p[-1] == '/') && (p[2] == '\0' || p[2] == '/'))
            return 1;
        p += 2;
    }
    return 0;
}

static int below_tripwire(const char *path)
{
    const char *t = getenv("LL_TRIPWIRE");
    const char *allow = getenv("LL_TRIPWIRE_ALLOW");

    if (t == NULL || path == NULL)
        return 0;
    if (!below_dir(path, t, 0))
        return 0;
    if (allow != NULL && allow[0] == '/' && below_dir(path, allow, 1) && !has_dotdot(path))
        return 0;
    return 1;
}

static void at_path(int dirfd, const char *name, char *out, size_t len)
{
    char link[64];
    ssize_t r;

    if (name != NULL && name[0] == '/') {
        snprintf(out, len, "%s", name);
        return;
    }
    if (dirfd == AT_FDCWD)
        snprintf(link, sizeof(link), "/proc/self/cwd");
    else
        snprintf(link, sizeof(link), "/proc/self/fd/%d", dirfd);
    r = syscall(SYS_readlinkat, AT_FDCWD, link, out, len - 1);
    if (r < 0)
        r = 0;
    out[r] = '\0';
    if (name != NULL && name[0] != '\0')
        snprintf(out + r, len - r, "/%s", name);
}

static void trip_at(const char *call, int dirfd, const char *name)
{
    char p[4096];

    if (getenv("LL_TRIPWIRE") == NULL)
        return;
    at_path(dirfd, name, p, sizeof(p));
    if (below_tripwire(p)) {
        fprintf(stderr, "TRIPWIRE: %s %s\n", call, p);
        fflush(stderr);
        abort();
    }
}

#define trip(call, path)    trip_at(call, AT_FDCWD, path)
#define trip_fd(call, fd)   trip_at(call, fd, "")
#define REAL(ret, name, ...) \
    static ret (*real_##name)(__VA_ARGS__); \
    if (real_##name == NULL) \
        real_##name = (ret (*)(__VA_ARGS__))dlsym(RTLD_NEXT, #name)

int unlink(const char *p) { trip("unlink", p); REAL(int, unlink, const char *); return real_unlink(p); }
int unlinkat(int d, const char *p, int f) { trip_at("unlinkat", d, p); REAL(int, unlinkat, int, const char *, int);
    return real_unlinkat(d, p, f); }
int rmdir(const char *p) { trip("rmdir", p); REAL(int, rmdir, const char *); return real_rmdir(p); }
int rename(const char *a, const char *b) { trip("rename", a); trip("rename", b);
    REAL(int, rename, const char *, const char *); return real_rename(a, b); }
int renameat(int da, const char *a, int db, const char *b) { trip_at("renameat", da, a); trip_at("renameat", db, b);
    REAL(int, renameat, int, const char *, int, const char *); return real_renameat(da, a, db, b); }
int renameat2(int da, const char *a, int db, const char *b, unsigned int f) { trip_at("renameat2", da, a);
    trip_at("renameat2", db, b); REAL(int, renameat2, int, const char *, int, const char *, unsigned int);
    return real_renameat2(da, a, db, b, f); }
int link(const char *a, const char *b) { trip("link", b); REAL(int, link, const char *, const char *);
    return real_link(a, b); }
int linkat(int da, const char *a, int db, const char *b, int f) { trip_at("linkat", db, b);
    REAL(int, linkat, int, const char *, int, const char *, int); return real_linkat(da, a, db, b, f); }
int symlink(const char *a, const char *b) { trip("symlink", b); REAL(int, symlink, const char *, const char *);
    return real_symlink(a, b); }
int symlinkat(const char *a, int d, const char *b) { trip_at("symlinkat", d, b);
    REAL(int, symlinkat, const char *, int, const char *); return real_symlinkat(a, d, b); }
int mkdir(const char *p, mode_t m) { trip("mkdir", p); REAL(int, mkdir, const char *, mode_t); return real_mkdir(p, m); }
int mkdirat(int d, const char *p, mode_t m) { trip_at("mkdirat", d, p); REAL(int, mkdirat, int, const char *, mode_t);
    return real_mkdirat(d, p, m); }
int mknod(const char *p, mode_t m, dev_t v) { trip("mknod", p); REAL(int, mknod, const char *, mode_t, dev_t);
    return real_mknod(p, m, v); }
int chmod(const char *p, mode_t m) { trip("chmod", p); REAL(int, chmod, const char *, mode_t); return real_chmod(p, m); }
int fchmod(int fd, mode_t m) { trip_fd("fchmod", fd); REAL(int, fchmod, int, mode_t); return real_fchmod(fd, m); }
int fchmodat(int d, const char *p, mode_t m, int f) { trip_at("fchmodat", d, p);
    REAL(int, fchmodat, int, const char *, mode_t, int); return real_fchmodat(d, p, m, f); }
int chown(const char *p, uid_t u, gid_t g) { trip("chown", p); REAL(int, chown, const char *, uid_t, gid_t);
    return real_chown(p, u, g); }
int lchown(const char *p, uid_t u, gid_t g) { trip("lchown", p); REAL(int, lchown, const char *, uid_t, gid_t);
    return real_lchown(p, u, g); }
int fchown(int fd, uid_t u, gid_t g) { trip_fd("fchown", fd); REAL(int, fchown, int, uid_t, gid_t);
    return real_fchown(fd, u, g); }
int fchownat(int d, const char *p, uid_t u, gid_t g, int f) { trip_at("fchownat", d, p);
    REAL(int, fchownat, int, const char *, uid_t, gid_t, int); return real_fchownat(d, p, u, g, f); }
int truncate(const char *p, off_t l) { trip("truncate", p); REAL(int, truncate, const char *, off_t);
    return real_truncate(p, l); }
int ftruncate(int fd, off_t l) { trip_fd("ftruncate", fd); REAL(int, ftruncate, int, off_t);
    return real_ftruncate(fd, l); }
int utimensat(int d, const char *p, const struct timespec t[2], int f) { trip_at("utimensat", d, p);
    REAL(int, utimensat, int, const char *, const struct timespec *, int); return real_utimensat(d, p, t, f); }
int futimens(int fd, const struct timespec t[2]) { trip_fd("futimens", fd);
    REAL(int, futimens, int, const struct timespec *); return real_futimens(fd, t); }
int utimes(const char *p, const struct timeval t[2]) { trip("utimes", p);
    REAL(int, utimes, const char *, const struct timeval *); return real_utimes(p, t); }
int lutimes(const char *p, const struct timeval t[2]) { trip("lutimes", p);
    REAL(int, lutimes, const char *, const struct timeval *); return real_lutimes(p, t); }
int setxattr(const char *p, const char *n, const void *v, size_t s, int f) { trip("setxattr", p);
    REAL(int, setxattr, const char *, const char *, const void *, size_t, int); return real_setxattr(p, n, v, s, f); }
int lsetxattr(const char *p, const char *n, const void *v, size_t s, int f) { trip("lsetxattr", p);
    REAL(int, lsetxattr, const char *, const char *, const void *, size_t, int); return real_lsetxattr(p, n, v, s, f); }
int fsetxattr(int fd, const char *n, const void *v, size_t s, int f) { trip_fd("fsetxattr", fd);
    REAL(int, fsetxattr, int, const char *, const void *, size_t, int); return real_fsetxattr(fd, n, v, s, f); }
int removexattr(const char *p, const char *n) { trip("removexattr", p);
    REAL(int, removexattr, const char *, const char *); return real_removexattr(p, n); }
int lremovexattr(const char *p, const char *n) { trip("lremovexattr", p);
    REAL(int, lremovexattr, const char *, const char *); return real_lremovexattr(p, n); }
int fremovexattr(int fd, const char *n) { trip_fd("fremovexattr", fd);
    REAL(int, fremovexattr, int, const char *); return real_fremovexattr(fd, n); }

#define WRITING(f) (((f) & O_ACCMODE) != O_RDONLY || ((f) & (O_CREAT | O_TRUNC)))

int open(const char *p, int f, ...)
{
    va_list ap;
    mode_t m;

    va_start(ap, f);
    m = va_arg(ap, mode_t);
    va_end(ap);
    if (WRITING(f))
        trip("open", p);
    REAL(int, open, const char *, int, ...);
    return real_open(p, f, m);
}

int open64(const char *p, int f, ...)
{
    va_list ap;
    mode_t m;

    va_start(ap, f);
    m = va_arg(ap, mode_t);
    va_end(ap);
    if (WRITING(f))
        trip("open64", p);
    REAL(int, open64, const char *, int, ...);
    return real_open64(p, f, m);
}

int openat(int d, const char *p, int f, ...)
{
    va_list ap;
    mode_t m;

    va_start(ap, f);
    m = va_arg(ap, mode_t);
    va_end(ap);
    if (WRITING(f))
        trip_at("openat", d, p);
    REAL(int, openat, int, const char *, int, ...);
    return real_openat(d, p, f, m);
}

int openat64(int d, const char *p, int f, ...)
{
    va_list ap;
    mode_t m;

    va_start(ap, f);
    m = va_arg(ap, mode_t);
    va_end(ap);
    if (WRITING(f))
        trip_at("openat64", d, p);
    REAL(int, openat64, int, const char *, int, ...);
    return real_openat64(d, p, f, m);
}

int creat(const char *p, mode_t m) { trip("creat", p); REAL(int, creat, const char *, mode_t); return real_creat(p, m); }
