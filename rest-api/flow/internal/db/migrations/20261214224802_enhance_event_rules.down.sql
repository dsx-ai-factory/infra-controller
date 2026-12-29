-- SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
-- SPDX-License-Identifier: Apache-2.0

-- Keep issued revisions reserved across rollback and re-upgrade. Detach the
-- allocator so dropping the column cannot delete and later restart it.
ALTER SEQUENCE event_rule_binding_revision_seq OWNED BY NONE;
ALTER TABLE event_rule_bindings DROP COLUMN revision;

ALTER TABLE event_rules DROP CONSTRAINT event_rules_name_key;

DROP INDEX events_rack_id_created_at_idx;
ALTER TABLE events DROP COLUMN rack_id;

ALTER TABLE events DROP COLUMN first_observed_at;
