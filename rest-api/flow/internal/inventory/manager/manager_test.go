// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package manager

import (
	"context"
	"testing"

	inventorystore "github.com/NVIDIA/infra-controller/rest-api/flow/internal/inventory/store"
	"github.com/google/uuid"
	"github.com/stretchr/testify/require"
)

type rackExternalIDStore struct {
	inventorystore.Store
	ctx    context.Context
	ids    []uuid.UUID
	result map[uuid.UUID]string
	err    error
	calls  int
}

func (s *rackExternalIDStore) GetRackExternalIDs(ctx context.Context, ids []uuid.UUID) (map[uuid.UUID]string, error) {
	s.ctx, s.ids = ctx, ids
	s.calls++
	return s.result, s.err
}

func TestManagerImpl_GetRackExternalIDs(t *testing.T) {
	for _, test := range []struct {
		name string
		err  error
	}{
		{name: "forwards query scope and identities"},
		{name: "preserves cancellation", err: context.Canceled},
	} {
		t.Run(test.name, func(t *testing.T) {
			ctx, cancel := context.WithCancel(t.Context())
			defer cancel()
			id, otherID := uuid.New(), uuid.New()
			store := &rackExternalIDStore{err: test.err}
			if test.err == nil {
				store.result = map[uuid.UUID]string{id: "rack-17"}
			}
			got, err := New(store).GetRackExternalIDs(ctx, []uuid.UUID{id, otherID})
			require.ErrorIs(t, err, test.err)
			require.Equal(t, store.result, got)
			require.Same(t, ctx, store.ctx)
			require.ElementsMatch(t, []uuid.UUID{id, otherID}, store.ids)
			require.Equal(t, 1, store.calls)
		})
	}
}
