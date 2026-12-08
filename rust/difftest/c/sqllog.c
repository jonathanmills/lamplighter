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
 * like, stage 3).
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
        now = (time_t)strtoll(fake, NULL, 10);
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
