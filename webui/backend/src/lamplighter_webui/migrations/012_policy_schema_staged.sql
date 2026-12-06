-- SPDX-License-Identifier: GPL-2.0-or-later
-- Copyright (C) 2026 Jonathan Mills
--
-- lamplighter_webui schema, version 12: policies whose type changes
-- Robinhood's schema (checksum, archive: a status manager adds columns to
-- ENTRIES). Such a policy is written only once its columns exist, or once
-- an operator has staged the schema change (schema_staged = 1) for a
-- maintenance window ("lamplighter --alter-db"). doc/policy-editor.md.

ALTER TABLE policies
    ADD COLUMN schema_staged TINYINT UNSIGNED NOT NULL DEFAULT 0;
