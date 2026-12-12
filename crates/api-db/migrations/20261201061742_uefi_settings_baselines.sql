-- SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
-- SPDX-License-Identifier: Apache-2.0

CREATE TABLE uefi_settings_baselines (
    hardware_class TEXT PRIMARY KEY,
    version VARCHAR(64) NOT NULL,
    settings JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_by VARCHAR(256) NOT NULL,
    CONSTRAINT uefi_settings_baselines_settings_object CHECK (jsonb_typeof(settings) = 'object')
);
