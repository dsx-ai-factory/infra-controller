// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package validation

import (
	"fmt"
	"strings"
)

// ValidateText rejects text that PostgreSQL cannot preserve without alteration.
// Empty text and literal backslash escapes are allowed; no normalization is applied.
func ValidateText(value string) error {
	if strings.ContainsRune(value, '\x00') {
		return fmt.Errorf("must not contain NUL bytes")
	}
	return nil
}
