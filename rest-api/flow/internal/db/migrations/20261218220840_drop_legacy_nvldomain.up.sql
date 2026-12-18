-- SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
-- SPDX-License-Identifier: Apache-2.0

-- Flow reads NVLink Domains from NICo Core and no longer reads or writes its
-- own Domain records or the rack Domain assignment.
ALTER TABLE rack DROP COLUMN nvldomain_id;
DROP TABLE nvldomain;
