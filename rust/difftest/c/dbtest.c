/*
 * SPDX-License-Identifier: CECILL-C
 * Copyright (C) 2026 Jonathan Mills
 *
 * dbtest (C side): load a configuration as the tools do (rbh_cfg_load),
 * connect to the database with the reference list manager's db_connect,
 * run each query given on the command line and print its result, for the
 * side-by-side tests of stage 2b (doc/RUST-PLAN.md). The Rust example
 * `dbtest` (lamplighter-listmgr) prints the same.
 *
 * Usage: dbtest FILE [ARG...]
 *   ARG: an SQL query (connecting first, if needed), "esc:TEXT" (print TEXT
 *   escaped), or an action run as lux-du runs it: @initfs (InitFS),
 *   @lmgrinit (ListMgr_Init, report-only), @checklastfs (CheckLastFS);
 *   and @lmgrcreate (ListMgr_Init creating the missing tables, to set up
 *   test databases: the Lustre one of setup_lustre.sh), @lmgralter
 *   (ListMgr_Init with LIF_ALTER_DB, as lamplighter --alter-db).
 */

#include "config.h"
#include "rbh_cfg.h"
#include "rbh_logs.h"
#include "list_mgr.h"
#include "database.h"

#include "rbh_misc.h"

#include <stdio.h>
#include <string.h>

static void esc(const char *s)
{
    putchar('"');
    for (; *s; s++) {
        unsigned char c = (unsigned char)*s;
        if (c < 0x20 || c >= 0x7f || c == '"' || c == '\\')
            printf("\\x%02x", c);
        else
            putchar(c);
    }
    putchar('"');
}

int main(int argc, char **argv)
{
    char err[4096] = "";
    db_conn_t conn;
    int i, rc, connected = 0;

    if (argc < 2) {
        fprintf(stderr, "usage: dbtest FILE [ARG...]\n");
        return 2;
    }
    if (rbh_cfg_load(0, argv[1], err)) {
        printf("ERROR ");
        esc(err);
        putchar('\n');
        return 1;
    }
    printf("OK\n");
    for (i = 2; i < argc; i++) {
        result_handle_t res = NULL;
        char *row[64];
        int j;

        if (!strcmp(argv[i], "@initfs")) {
            char id[128];

            rc = InitFS();
            snprintf(id, sizeof(id), DFID_NOBRACE, PFID(get_root_id()));
            printf("initfs rc=%d fs_key=%llX root=%s\n", rc,
                   (unsigned long long)get_fskey(), id);
            continue;
        }
        if (!strcmp(argv[i], "@lmgrinit")) {
            rc = ListMgr_Init(LIF_REPORT_ONLY);
            printf("lmgrinit rc=%d acct=%d\n", rc, lmgr_config.acct);
            continue;
        }
        if (!strcmp(argv[i], "@lmgrcreate")) {
            /* creating the accounting table logs its progress */
            rc = InitializeLogs("dbtest");
            if (rc == 0)
                rc = ListMgr_Init(0);
            printf("lmgrcreate rc=%d\n", rc);
            continue;
        }
        if (!strcmp(argv[i], "@lmgralter")) {
            /* ListMgr_Init as lamplighter --alter-db runs it */
            rc = InitializeLogs("dbtest");
            if (rc == 0)
                rc = ListMgr_Init(LIF_ALTER_DB);
            printf("lmgralter rc=%d\n", rc);
            continue;
        }
        if (!strcmp(argv[i], "@checklastfs")) {
            rc = CheckLastFS();
            printf("checklastfs rc=%d\n", rc);
            continue;
        }
        if (!connected) {
            rc = db_connect(&conn);
            printf("connect rc=%d\n", rc);
            if (rc)
                return 1;
            connected = 1;
        }
        if (!strncmp(argv[i], "esc:", 4)) {
            char out[4096];

            db_escape_string(&conn, out, sizeof(out), argv[i] + 4);
            printf("escaped ");
            esc(out);
            putchar('\n');
            continue;
        }
        rc = db_exec_sql(&conn, argv[i], &res);
        printf("query ");
        esc(argv[i]);
        printf(" rc=%d\n", rc);
        if (rc)
            continue;
        printf("rows=%d\n", db_result_nb_records(&conn, &res));
        while (db_next_record(&conn, &res, row, 64) == DB_SUCCESS) {
            printf("row");
            for (j = 0; j < 64 && row[j]; j++) {
                putchar(' ');
                esc(row[j]);
            }
            putchar('\n');
        }
        db_result_free(&conn, &res);
    }
    if (connected)
        db_close_conn(&conn);
    return 0;
}
