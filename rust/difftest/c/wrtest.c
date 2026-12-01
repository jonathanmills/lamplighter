/*
 * SPDX-License-Identifier: CECILL-C
 * Copyright (C) 2026 Jonathan Mills
 *
 * wrtest (C side): the list manager's writes, for the side-by-side tests
 * of stage 5a (doc/RUST-PLAN.md). Loads a configuration as the tools do,
 * then runs each operation given on the command line with the reference
 * list manager and prints its return code. The Rust example `wrtest`
 * (lamplighter-listmgr) does the same with the Rust list manager; the
 * harness also compares the SQL both send and the tables they leave.
 *
 * Usage: wrtest FILE OP...
 *   @lmgrinit             ListMgr_Init (report-only) and ListMgr_InitAccess
 *   @clear                empty the entry tables (own connection)
 *   insert|ID|ATTRS       ListMgr_Insert, update_if_exists false
 *   upsert|ID|ATTRS       ListMgr_Insert, update_if_exists true
 *   batch|ID|ATTRS|ID|ATTRS...    ListMgr_BatchInsert (false)
 *   bupsert|ID|ATTRS|...  ListMgr_BatchInsert (true)
 *   update|ID|ATTRS       ListMgr_Update
 *   remove|ID|ATTRS       ListMgr_Remove, last=true
 *   unlink|ID|ATTRS       ListMgr_Remove, last=false
 *   removenull|ID         ListMgr_Remove, no attributes, last=true
 *   force                 ListMgr_ForceCommitFlag(true)
 *   committed             ListMgr_GetCommitStatus
 *   close                 ListMgr_CloseAccess (flushes periodic commits)
 *   dump|TABLE            the rows of a table, ordered (own connection)
 * ID is a database key (<fs_key>:<inode> in hexadecimal). ATTRS is a list
 * of column=value separated by '&', values with %XX escapes: the columns
 * of the standard attributes, of statuses (<policy>_status) and of status
 * manager attributes.
 */

#include "config.h"
#include "rbh_cfg.h"
#include "rbh_logs.h"
#include "list_mgr.h"
#include "database.h"
#include "listmgr_common.h"
#include "status_manager.h"

#include "rbh_misc.h"

#include <mysql.h>
#include <stdio.h>
#include <stdlib.h>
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

/* decode %XX in place */
static void unescape(char *s)
{
    char *o = s;

    for (; *s; s++) {
        if (s[0] == '%' && s[1] && s[2]) {
            char hex[3] = { s[1], s[2], 0 };

            *o++ = (char)strtol(hex, NULL, 16);
            s += 2;
        } else
            *o++ = *s;
    }
    *o = '\0';
}

/* set one attribute by its column name */
static int set_attr(attr_set_t *a, const char *col, char *val)
{
    db_type_u u;
    int i;

    for (i = 0; i < ATTR_COUNT; i++) {
        db_type_e t = field_infos[i].db_type;
        char *addr = (char *)&a->attr_values + field_infos[i].offset;

        if (strcmp(field_infos[i].field_name, col))
            continue;
        if (t == DB_STRIPE_INFO || t == DB_STRIPE_ITEMS)
            return -1;
        if (parsedbtype(val, t, &u) != 1)
            return -1;
        if (t == DB_TEXT || t == DB_ENUM_FTYPE) {
            /* bounded: the column's size */
            snprintf(addr, field_infos[i].db_type_size + 1, "%s", val);
        } else if (t == DB_UIDGID && !global_config.uid_gid_as_numbers) {
            snprintf(((uidgid_u *)addr)->txt, RBH_LOGIN_MAX, "%s", val);
        } else
            union_get_value(addr, t, &u);
        attr_mask_set_index(&a->attr_mask, i);
        return 0;
    }
    for (i = 0; i < sm_inst_count; i++) {
        sm_instance_t *smi = get_sm_instance(i);

        if (strcmp(smi->db_field, col))
            continue;
        sm_status_ensure_alloc(&a->attr_values.sm_status);
        STATUS_ATTR(a, i) = strdup(val);
        ATTR_MASK_STATUS_SET(a, i);
        return 0;
    }
    for (i = 0; i < sm_attr_count; i++) {
        db_type_e t = sm_attr_info[i].def->db_type;

        if (strcmp(sm_attr_info[i].db_attr_name, col))
            continue;
        if (parsedbtype(val, t, &u) != 1)
            return -1;
        sm_info_ensure_alloc(&a->attr_values.sm_info);
        a->attr_values.sm_info[i] = dup_value(t, u);
        a->attr_mask.sm_info |= 1LL << i;
        return 0;
    }
    return -1;
}

/* "col=val&col=val" */
static int parse_attrs(attr_set_t *a, char *list)
{
    char *save = NULL, *item;

    memset(a, 0, sizeof(*a));
    for (item = strtok_r(list, "&", &save); item;
         item = strtok_r(NULL, "&", &save)) {
        char *eq = strchr(item, '=');

        if (eq == NULL)
            return -1;
        *eq = '\0';
        unescape(eq + 1);
        if (set_attr(a, item, eq + 1)) {
            fprintf(stderr, "wrtest: cannot set '%s'\n", item);
            return -1;
        }
    }
    return 0;
}

static int parse_id(char *s, entry_id_t *id)
{
    memset(id, 0, sizeof(*id));
    return pk2entry_id(NULL, s, id);
}

/* split "a|b|c" into fields (in place) */
static int split(char *s, char **f, int max)
{
    int n = 0;

    f[n++] = s;
    for (; *s && n < max; s++)
        if (*s == '|') {
            *s = '\0';
            f[n++] = s + 1;
        }
    return n;
}

static void query(const char *q)
{
    db_conn_t conn;
    result_handle_t res;
    char *row[64];
    int j, rc;

    rc = db_connect(&conn);
    if (rc) {
        printf("connect rc=%d\n", rc);
        return;
    }
    rc = db_exec_sql(&conn, q, &res);
    if (rc == 0) {
        int nf = mysql_num_fields(res);

        while (db_next_record(&conn, &res, row, 64) == DB_SUCCESS) {
            printf("row");
            for (j = 0; j < nf && j < 64; j++) {
                putchar(' ');
                if (row[j])
                    esc(row[j]);
                else
                    printf("NULL");
            }
            putchar('\n');
        }
        db_result_free(&conn, &res);
    } else
        printf("query rc=%d\n", rc);
    db_close_conn(&conn);
}

static void exec_own(const char *q)
{
    db_conn_t conn;

    if (db_connect(&conn) == 0) {
        db_exec_sql(&conn, q, NULL);
        db_close_conn(&conn);
    }
}

int main(int argc, char **argv)
{
    char err[4096] = "";
    lmgr_t lmgr;
    int i, rc;

    if (argc < 2) {
        fprintf(stderr, "usage: wrtest FILE OP...\n");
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
        char *f[256];
        char *op = strdup(argv[i]);
        int n = split(op, f, 256);

        fflush(stdout);
        if (!strcmp(f[0], "@lmgrinit")) {
            rc = ListMgr_Init(LIF_REPORT_ONLY);
            printf("lmgrinit rc=%d", rc);
            if (rc == 0) {
                rc = ListMgr_InitAccess(&lmgr);
                printf(" access=%d", rc);
            }
            putchar('\n');
        } else if (!strcmp(f[0], "@clear")) {
            exec_own("DELETE FROM ENTRIES");
            exec_own("DELETE FROM NAMES");
            exec_own("DELETE FROM ANNEX_INFO");
            exec_own("DELETE FROM SOFT_RM");
            printf("clear\n");
        } else if (!strcmp(f[0], "dump") && n == 2) {
            char q[256];

            printf("dump %s\n", f[1]);
            snprintf(q, sizeof(q), "SELECT * FROM %s ORDER BY 1,2", f[1]);
            query(q);
        } else if (!strcmp(f[0], "force")) {
            ListMgr_ForceCommitFlag(&lmgr, true);
            printf("force\n");
        } else if (!strcmp(f[0], "committed")) {
            printf("committed %d\n", ListMgr_GetCommitStatus(&lmgr));
        } else if (!strcmp(f[0], "close")) {
            rc = ListMgr_CloseAccess(&lmgr);
            printf("close rc=%d\n", rc);
        } else if (!strcmp(f[0], "removenull") && n == 2) {
            entry_id_t id;

            if (parse_id(f[1], &id))
                goto bad;
            rc = ListMgr_Remove(&lmgr, &id, NULL, true);
            printf("removenull rc=%d\n", rc);
        } else if ((!strcmp(f[0], "batch") || !strcmp(f[0], "bupsert"))
                   && n >= 3 && n % 2 == 1) {
            int k, count = (n - 1) / 2;
            entry_id_t ids[128], *pids[128];
            attr_set_t attrs[128], *pattrs[128];

            if (count > 128)
                goto bad;
            for (k = 0; k < count; k++) {
                if (parse_id(f[1 + 2 * k], &ids[k])
                    || parse_attrs(&attrs[k], f[2 + 2 * k]))
                    goto bad;
                pids[k] = &ids[k];
                pattrs[k] = &attrs[k];
            }
            rc = ListMgr_BatchInsert(&lmgr, pids, pattrs, count,
                                     f[0][1] == 'u');
            printf("%s rc=%d\n", f[0], rc);
        } else if (n == 3) {
            entry_id_t id;
            attr_set_t a;

            if (parse_id(f[1], &id) || parse_attrs(&a, f[2]))
                goto bad;
            if (!strcmp(f[0], "insert"))
                rc = ListMgr_Insert(&lmgr, &id, &a, false);
            else if (!strcmp(f[0], "upsert"))
                rc = ListMgr_Insert(&lmgr, &id, &a, true);
            else if (!strcmp(f[0], "update"))
                rc = ListMgr_Update(&lmgr, &id, &a);
            else if (!strcmp(f[0], "remove"))
                rc = ListMgr_Remove(&lmgr, &id, &a, true);
            else if (!strcmp(f[0], "unlink"))
                rc = ListMgr_Remove(&lmgr, &id, &a, false);
            else
                goto bad;
            printf("%s rc=%d\n", f[0], rc);
        } else
            goto bad;
        free(op);
        continue;
 bad:
        fprintf(stderr, "wrtest: bad operation '%s'\n", argv[i]);
        return 2;
    }
    return 0;
}
