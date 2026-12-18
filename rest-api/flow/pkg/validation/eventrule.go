// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

// Package validation exposes transport-independent Flow limits and validation.
package validation

import (
	"fmt"
	"strings"
	"unicode/utf8"
)

// MaxEventRuleNameBytes is the maximum UTF-8 byte length of an event-rule name.
const MaxEventRuleNameBytes = 128

// MaxEventRuleDescriptionBytes is the REST policy-creation description limit in
// UTF-8 bytes. The v1 Flow RPC preserves support for longer descriptions.
const MaxEventRuleDescriptionBytes = 1024

// ValidateEventRuleName checks the shared policy-name contract without normalizing it.
func ValidateEventRuleName(name string) error {
	if !utf8.ValidString(name) {
		return fmt.Errorf("event rule name must be valid UTF-8")
	}
	if strings.ContainsRune(name, '\x00') {
		return fmt.Errorf("event rule name contains a NUL byte")
	}

	trimmed := strings.TrimSpace(name)
	if trimmed == "" {
		return fmt.Errorf("event rule name is empty")
	}
	if name != trimmed {
		return fmt.Errorf("event rule name contains leading or trailing whitespace")
	}
	if len(name) > MaxEventRuleNameBytes {
		return fmt.Errorf("event rule name exceeds %d bytes", MaxEventRuleNameBytes)
	}
	return nil
}
