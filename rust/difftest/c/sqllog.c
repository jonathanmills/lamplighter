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
 */

#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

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
    return real(t);
}
