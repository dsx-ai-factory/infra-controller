// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package storetest

import (
	"context"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
)

func TestReceiveRaceResult(t *testing.T) {
	for _, test := range []struct {
		name    string
		expired bool
		values  []int
	}{
		{name: "ready results", values: []int{11, 22}},
		{name: "expired deadline preserves queued results", expired: true, values: []int{11, 22}},
		{name: "expired deadline reports missing result", expired: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			deadline := time.Now().Add(10 * time.Second)
			if test.expired {
				deadline = time.Now().Add(-time.Second)
			}
			ctx, cancel := context.WithDeadline(t.Context(), deadline)
			defer cancel()
			if test.expired {
				require.ErrorIs(t, ctx.Err(), context.DeadlineExceeded)
			}
			results := make(chan int, len(test.values))
			for _, value := range test.values {
				results <- value
			}
			for _, expected := range test.values {
				result, err := receiveRaceResult(ctx, results)
				require.NoError(t, err)
				require.Equal(t, expected, result)
			}
			if len(test.values) == 0 {
				result, err := receiveRaceResult(ctx, results)
				require.ErrorIs(t, err, context.DeadlineExceeded)
				require.Zero(t, result)
			}
		})
	}
}
