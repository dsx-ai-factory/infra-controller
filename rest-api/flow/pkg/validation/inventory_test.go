// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package validation

import (
	"testing"

	"github.com/stretchr/testify/require"
)

func TestValidateExternalID(t *testing.T) {
	for _, test := range []struct {
		name, value string
		bad         bool
	}{
		{name: "ordinary ID", value: "rack-17"},
		{name: "literal percent escape", value: "rack-%0017"},
		{name: "Unicode ID", value: "机架-17"},
		{name: "Unicode replacement character", value: "rack-\ufffd17"},
		{name: "invalid UTF-8", value: "rack-\xff17", bad: true},
		{name: "empty", bad: true},
		{name: "NUL", value: "rack-\x0017", bad: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			err := ValidateExternalID(test.value)
			if test.bad {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
			}
		})
	}
}
