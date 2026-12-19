# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""The Policy Editor (doc/policy-editor.md).

Admins create, change and delete policies in the web UI. Each policy is a
structured document stored in lamplighter_webui.policies (the desired
state) and rendered to one config file in a directory that the
hand-written config pulls in with %include. The core reads only the files;
the editor never touches hand-written config.

- schema:    the single schema: policy types, attributes, operators, values
             (Tier 1 validation, and what the form is built from)
- render:    document -> config text (byte-for-byte what goes on disk),
             line map and the plain-English summary
- checker:   Tier 2: the core's own parser (lamplighter --test-syntax)
- listing:   the policies in the site's own files, read-only (--list-policies)
- managed:   the managed directory: atomic writes, history, quarantine
- state:     the policies and policy_history tables
- reconcile: makes the directory match the table (report-only by default)
"""
