-- SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
-- SPDX-License-Identifier: Apache-2.0

-- Resolve duplicate names before upgrading; preserve policy IDs and bindings.
ALTER TABLE event_rules ADD CONSTRAINT event_rules_name_key UNIQUE (name);
