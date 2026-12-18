-- SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
-- SPDX-License-Identifier: Apache-2.0

-- Restore the predecessor schema without the dropped records.
CREATE TABLE nvldomain (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    name character varying,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    deleted_at timestamp with time zone,
    external_id text UNIQUE,
    nmxc_cluster_id uuid,
    CONSTRAINT nvldomain_pkey PRIMARY KEY (id),
    CONSTRAINT nvldomain_name_idx UNIQUE (name)
);
ALTER TABLE rack ADD COLUMN nvldomain_id uuid;
