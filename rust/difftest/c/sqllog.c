/*
 * SPDX-License-Identifier: CECILL-C
 * Copyright (C) 2026 Jonathan Mills
 *
 * sqllog: an LD_PRELOAD shim on libmariadb's mysql_real_query that
 * appends every query to the file named by $LL_SQL_LOG, one per line
 * (newlines escaped), then runs it. The C tools and the Rust ones both
 * call libmariadb, so the side-by-side tests of stage 2b can compare the
 * SQL each side sends (doc/RUST-PLAN.md).
 */

#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>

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
