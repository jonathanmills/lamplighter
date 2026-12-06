-- SPDX-License-Identifier: GPL-2.0-or-later
-- Copyright (C) 2026 Jonathan Mills
--
-- lamplighter_webui schema, version 9: the Policy Editor's desired state
-- (doc/policy-editor.md, "State and reconciliation"). One row per
-- editor-managed policy; the files in the managed directory are rendered
-- from these rows. Robinhood's own database is never written.

CREATE TABLE policies (
    id           VARCHAR(40) NOT NULL PRIMARY KEY,   -- validated slug: policy name and file name
    fs_name      VARCHAR(255) NOT NULL,              -- identity guard: filesystem ...
    db_name      VARCHAR(64) NOT NULL,               -- ... and Robinhood database it was written for
    doc          LONGTEXT NOT NULL,                  -- the policy document (JSON, with schema_version)
    revision     INT UNSIGNED NOT NULL DEFAULT 1,    -- optimistic concurrency: +1 per change
    enabled      BOOLEAN NOT NULL DEFAULT TRUE,
    created_at   TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    modified_at  TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
    modified_by  VARCHAR(127) NOT NULL,
    CONSTRAINT policies_doc_json CHECK (JSON_VALID(doc))
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

-- Append-only: every create, update, delete and adoption, with the
-- document and the rendered file before and after.
CREATE TABLE policy_history (
    id           BIGINT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY,
    policy_id    VARCHAR(40) NOT NULL,
    revision     INT UNSIGNED NOT NULL,
    action       ENUM('create', 'update', 'delete', 'adopt', 'confirm-identity') NOT NULL,
    changed_at   TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    changed_by   VARCHAR(127) NOT NULL,
    doc_before   LONGTEXT NULL,
    doc_after    LONGTEXT NULL,
    text_before  LONGTEXT NULL,
    text_after   LONGTEXT NULL,
    KEY by_policy (policy_id, id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
