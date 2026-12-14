-- SPDX-License-Identifier: GPL-2.0-or-later
-- Copyright (C) 2026 Jonathan Mills
--
-- lamplighter_webui schema, version 14: the Triage page became Activity
-- (1.4.1), and its report sources were renamed with it.

UPDATE reports SET source = 'activity-jobs' WHERE source = 'triage-jobs';
UPDATE reports SET source = 'activity-targets' WHERE source = 'triage-targets';
