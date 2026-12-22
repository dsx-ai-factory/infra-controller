-- SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
-- SPDX-License-Identifier: Apache-2.0

-- Keep the legacy spelling while adding the lowercase SKU that Scout requests.
UPDATE machine_validation_tests
SET supported_platforms = array_append(supported_platforms, '965_xxxxx_xxxx_xxx')
WHERE '965_XXXXX_XXXX_XXX' = ANY(supported_platforms)
  AND NOT ('965_xxxxx_xxxx_xxx' = ANY(supported_platforms));
