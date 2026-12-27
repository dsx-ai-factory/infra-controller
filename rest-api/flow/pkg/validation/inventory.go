// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package validation

import (
	"fmt"
	"strings"
	"unicode/utf8"
)

// ValidateExternalID checks an inventory identifier without normalizing it.
// NUL cannot be preserved in PostgreSQL text and must not change an exact lookup.
func ValidateExternalID(value string) error {
	if !utf8.ValidString(value) {
		return fmt.Errorf("external ID must be valid UTF-8")
	}
	if value == "" {
		return fmt.Errorf("external ID is required")
	}
	if strings.ContainsRune(value, '\x00') {
		return fmt.Errorf("external ID must not contain NUL bytes")
	}
	return nil
}
