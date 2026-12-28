-- SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
-- SPDX-License-Identifier: Apache-2.0

-- Soft-deleted components keep their external_id, so they must not block a live
-- component from being linked to the same Core machine.
DROP INDEX component_type_external_id_idx;
CREATE UNIQUE INDEX component_type_external_id_idx ON component (type, external_id) WHERE external_id IS NOT NULL AND deleted_at IS NULL;
