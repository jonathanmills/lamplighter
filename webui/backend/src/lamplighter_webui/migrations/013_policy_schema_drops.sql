-- SPDX-License-Identifier: GPL-2.0-or-later
-- Copyright (C) 2026 Jonathan Mills
--
-- lamplighter_webui schema, version 13: removals not yet carried out on
-- disk: every deleted policy, and confirmed schema drops (a change of type
-- of a policy whose columns exist). Kept until the file no longer defines
-- the policy, so neither is lost when its own file sync could not finish
-- (writes off, a busy lock...), and a leftover file is never "adopted".

CREATE TABLE policy_schema_drops (
    policy_id     VARCHAR(40) NOT NULL PRIMARY KEY,
    confirmed_by  VARCHAR(127) NOT NULL,
    confirmed_at  TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
