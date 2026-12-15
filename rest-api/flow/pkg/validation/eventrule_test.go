// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package validation

import (
	"strings"
	"testing"

	"github.com/stretchr/testify/require"
)

func TestValidateEventRuleName(t *testing.T) {
	for _, tc := range []struct {
		name, value string
		bad         bool
	}{
		{name: "normal name", value: "Leakage policy"},
		{name: "ordinary exact name", value: "AB"},
		{name: "Unicode replacement character", value: "A\ufffdB"},
		{name: "invalid UTF-8", value: "A\xffB", bad: true},
		{name: "embedded NUL", value: "A\x00B", bad: true},
		{name: "empty", bad: true},
		{name: "leading Unicode whitespace", value: "\u2003Policy", bad: true},
		{name: "trailing whitespace", value: "Policy ", bad: true},
		{name: "ASCII byte limit", value: strings.Repeat("a", MaxEventRuleNameBytes)},
		{name: "Unicode byte limit", value: strings.Repeat("é", MaxEventRuleNameBytes/2)},
		{name: "Unicode over byte limit", value: strings.Repeat("é", MaxEventRuleNameBytes/2) + "a", bad: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			err := ValidateEventRuleName(tc.value)
			if tc.bad {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
			}
		})
	}
}
