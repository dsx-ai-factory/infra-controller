// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package validation

import (
	"github.com/stretchr/testify/require"
	"testing"
)

func TestValidateText(t *testing.T) {
	for _, test := range []struct {
		name, value string
		bad         bool
	}{
		{name: "empty optional text"},
		{name: "Unicode and internal whitespace", value: "Café\tpolicy\ntext"},
		{name: "literal escape", value: `A\u0000B`},
		{name: "embedded NUL", value: "A\x00B", bad: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			err := ValidateText(test.value)
			if test.bad {
				require.ErrorContains(t, err, "NUL")
			} else {
				require.NoError(t, err)
			}
		})
	}
}
