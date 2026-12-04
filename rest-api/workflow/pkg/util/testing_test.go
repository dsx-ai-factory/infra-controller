// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package util

import (
	"context"
	"testing"

	"github.com/stretchr/testify/require"
)

func TestInventoryGrantHook_BeforeQuery(t *testing.T) {
	ctx := context.Background()
	dbSession := TestInitDB(t)
	defer dbSession.Close()
	var staleCalls, firstCalls, secondCalls int
	var stopped context.Context
	t.Run("import stops before the grant lock", func(t *testing.T) {
		stopped = TestBeforeInventoryGrantLock(ctx, t, dbSession, func() error {
			staleCalls++
			return nil
		})
	})
	if stopped == nil {
		// A subtest filter skipped the import whose cleanup this test observes.
		return
	}
	first := TestBeforeInventoryGrantLock(ctx, t, dbSession, func() error {
		firstCalls++
		return nil
	})
	second := TestBeforeInventoryGrantLock(ctx, t, dbSession, func() error {
		secondCalls++
		return nil
	})
	acquire := func(importCtx context.Context) {
		t.Helper()
		var acquired bool
		err := dbSession.DB.NewRaw("SELECT pg_try_advisory_xact_lock(?)", int64(1)).Scan(importCtx, &acquired)
		require.NoError(t, err)
		require.True(t, acquired)
	}

	// A cancelled import and an ordinary query on a live import must leave the callbacks alone.
	var value int
	_, err := dbSession.DB.NewRaw("SELECT pg_try_advisory_xact_lock(?)", int64(1)).Exec(stopped)
	require.ErrorIs(t, err, context.Canceled)
	require.NoError(t, dbSession.DB.NewRaw("SELECT 1").Scan(second, &value))
	require.Zero(t, secondCalls)

	// Both importers are live on the same session. Only the one issuing the query may fire.
	acquire(second)
	require.Zero(t, firstCalls)
	require.Equal(t, 1, secondCalls)
	acquire(first)
	acquire(second)
	require.Equal(t, 1, firstCalls)
	require.Equal(t, 1, secondCalls)
	require.Zero(t, staleCalls)
}
