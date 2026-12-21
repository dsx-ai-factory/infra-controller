// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package validation

import (
	"fmt"
	"strings"
	"unicode/utf8"
)

// ValidateText rejects text that PostgreSQL cannot preserve without alteration.
// Empty text and literal backslash escapes are allowed; no normalization is applied.
func ValidateText(value string) error {
	if !utf8.ValidString(value) {
		return fmt.Errorf("must be valid UTF-8")
	}
	if strings.ContainsRune(value, '\x00') {
		return fmt.Errorf("must not contain NUL bytes")
	}
	return nil
}
