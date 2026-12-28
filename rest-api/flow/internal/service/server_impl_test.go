// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package service

import (
	"testing"

	inventorymanager "github.com/NVIDIA/infra-controller/rest-api/flow/internal/inventory/manager"
	"github.com/stretchr/testify/require"
)

func TestNewServerImplementation(t *testing.T) {
	for _, test := range []struct {
		name          string
		withInventory bool
	}{
		{name: "event rules with inventory", withInventory: true},
		{name: "event rules require inventory"},
	} {
		t.Run(test.name, func(t *testing.T) {
			var inventory inventorymanager.Manager
			if test.withInventory {
				inventory = newMockManager()
			}
			events := &mockEventRuleManager{}
			server, err := newServerImplementation(inventory, nil, nil, nil, nil, nil, events, nil, nil)
			if !test.withInventory {
				require.ErrorContains(t, err, "inventory manager is required when event rules are configured")
				require.Nil(t, server)
				return
			}
			require.NoError(t, err)
			require.Same(t, inventory, server.inventoryManager)
			require.Same(t, events, server.eventRuleManager)
		})
	}
}
