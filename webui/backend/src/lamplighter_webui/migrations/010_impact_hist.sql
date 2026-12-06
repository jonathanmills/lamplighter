-- SPDX-License-Identifier: GPL-2.0-or-later
-- Copyright (C) 2026 Jonathan Mills
--
-- lamplighter_webui schema, version 10: the Policy Editor's impact preview
-- (policyeditor/impact.py; doc/policy-editor.md, "Impact preview").
-- Entries and bytes per cell of (fileclass list, type, size band, access
-- age band, modify age band), newest collector run only. Bands: see
-- impact.SIZE_EDGES / AGE_EDGES (odd = exactly an edge, even = between
-- edges, 255 = no value). cut = the fileclass list was longer than 255
-- bytes, so its classes are unknown.

CREATE TABLE impact_hist (
    run_id       BIGINT UNSIGNED NOT NULL,
    fileclass    VARCHAR(255) NOT NULL,
    cut          TINYINT UNSIGNED NOT NULL,
    type         VARCHAR(8) NOT NULL,
    size_band    TINYINT UNSIGNED NOT NULL,
    access_band  TINYINT UNSIGNED NOT NULL,
    modify_band  TINYINT UNSIGNED NOT NULL,
    entries      BIGINT UNSIGNED NOT NULL,
    bytes        BIGINT UNSIGNED NOT NULL,
    PRIMARY KEY (run_id, fileclass, cut, type, size_band, access_band, modify_band),
    CONSTRAINT impact_hist_run FOREIGN KEY (run_id) REFERENCES collector_runs (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
