-- SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
-- SPDX-License-Identifier: Apache-2.0

-- One allocator is shared by every binding, including recreated bindings.
CREATE SEQUENCE event_rule_binding_revision_seq AS bigint NO CYCLE;
ALTER TABLE event_rule_bindings ADD COLUMN revision bigint NOT NULL
    DEFAULT nextval('event_rule_binding_revision_seq');
ALTER SEQUENCE event_rule_binding_revision_seq OWNED BY event_rule_bindings.revision;
ALTER TABLE event_rule_bindings ADD CONSTRAINT event_rule_bindings_revision_check
    CHECK (revision > 0);
