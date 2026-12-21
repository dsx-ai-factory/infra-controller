// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package validation

import (
	"testing"

	"github.com/stretchr/testify/require"
)

func TestValidateText(t *testing.T) {
	for _, test := range []struct {
		name, value string
		wantErr     string
	}{
		{name: "empty optional text"},
		{name: "Unicode and internal whitespace", value: "Café\tpolicy\ntext"},
		{name: "valid replacement character", value: "A�B"},
		{name: "literal escape", value: `A\u0000B`},
		{name: "literal byte escape", value: `A\xffB`},
		{name: "embedded NUL", value: "A\x00B", wantErr: "NUL"},
		{name: "invalid UTF-8", value: "A\xffB", wantErr: "must be valid UTF-8"},
	} {
		t.Run(test.name, func(t *testing.T) {
			err := ValidateText(test.value)
			if test.wantErr != "" {
				require.ErrorContains(t, err, test.wantErr)
			} else {
				require.NoError(t, err)
			}
		})
	}
}
