-- SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
-- SPDX-License-Identifier: Apache-2.0

-- Dropping the owned column also removes its sequence.
ALTER TABLE event_rule_bindings DROP COLUMN revision;

ALTER TABLE event_rules DROP CONSTRAINT event_rules_name_key;

DROP INDEX events_rack_id_created_at_idx;
ALTER TABLE events DROP COLUMN rack_id;

ALTER TABLE events DROP COLUMN first_observed_at;
