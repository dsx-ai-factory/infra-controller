-- SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
-- SPDX-License-Identifier: Apache-2.0

-- Older event records have no source observation timestamp.
ALTER TABLE events ADD COLUMN first_observed_at timestamp with time zone;

-- Preserve the source Rack independently of later component moves.
-- Older events retain NULL because their original Rack cannot be reconstructed.
ALTER TABLE events ADD COLUMN rack_id uuid;
CREATE INDEX events_rack_id_created_at_idx ON events (rack_id, created_at DESC, id DESC);

-- Resolve duplicate names before upgrading; preserve policy IDs and bindings.
ALTER TABLE event_rules ADD CONSTRAINT event_rules_name_key UNIQUE (name);

-- One allocator is shared by every binding, including recreated bindings.
-- Rollback deliberately retains it, so re-upgrade must reuse its counter.
CREATE SEQUENCE IF NOT EXISTS event_rule_binding_revision_seq AS bigint NO CYCLE;
ALTER TABLE event_rule_bindings ADD COLUMN revision bigint NOT NULL
    DEFAULT nextval('event_rule_binding_revision_seq');
ALTER SEQUENCE event_rule_binding_revision_seq OWNED BY event_rule_bindings.revision;
ALTER TABLE event_rule_bindings ADD CONSTRAINT event_rule_bindings_revision_check
    CHECK (revision > 0);
