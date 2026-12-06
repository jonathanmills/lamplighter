-- SPDX-License-Identifier: GPL-2.0-or-later
-- Copyright (C) 2026 Jonathan Mills
--
-- lamplighter_webui schema, version 11: two-person approval of destructive
-- policies (purge). doc is the newest revision (perhaps a draft);
-- approved_doc is the revision a second person approved, which is what is
-- written to disk while a newer draft waits (doc/policy-editor.md).

ALTER TABLE policies
    ADD COLUMN approved_doc LONGTEXT NULL,
    ADD COLUMN approved_revision INT UNSIGNED NULL,
    ADD COLUMN approved_by VARCHAR(127) NULL,
    ADD COLUMN approved_at TIMESTAMP NULL,
    ADD CONSTRAINT policies_approved_json CHECK (approved_doc IS NULL OR JSON_VALID(approved_doc));

ALTER TABLE policy_history
    MODIFY COLUMN action ENUM('create', 'update', 'delete', 'adopt', 'confirm-identity', 'approve') NOT NULL;
