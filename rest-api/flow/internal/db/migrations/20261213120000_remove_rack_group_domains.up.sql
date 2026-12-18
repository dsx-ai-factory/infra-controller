-- SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
-- SPDX-License-Identifier: Apache-2.0

-- Flow reads NVLink Domains from NICo Core, so drop the Domains that inventory
-- sync derived from rack groups and unassign their racks.
UPDATE rack SET nvldomain_id = NULL
WHERE nvldomain_id IN (SELECT id FROM nvldomain WHERE external_id IS NOT NULL);
DELETE FROM nvldomain WHERE external_id IS NOT NULL;
