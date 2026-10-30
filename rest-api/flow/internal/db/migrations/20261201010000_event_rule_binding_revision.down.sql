-- SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
-- SPDX-License-Identifier: Apache-2.0

-- Dropping the owned column also removes its sequence.
ALTER TABLE event_rule_bindings DROP COLUMN revision;
