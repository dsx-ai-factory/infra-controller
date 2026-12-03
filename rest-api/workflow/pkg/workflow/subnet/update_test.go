// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package subnet

import (
	"errors"
	"testing"
	"time"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	cwm "github.com/NVIDIA/infra-controller/rest-api/workflow/internal/metrics"
	subnetActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/subnet"
	"github.com/google/uuid"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	"go.temporal.io/sdk/temporal"
	"go.temporal.io/sdk/testsuite"
)

// TestUpdateSubnetInventory checks which committed events reach metrics and
// which activity error the workflow returns to its caller.
func TestUpdateSubnetInventory(t *testing.T) {
	deleted := time.Date(2026, time.July, 1, 12, 30, 0, 123456000, time.UTC)
	events := []cwm.InventoryObjectLifecycleEvent{{ObjectID: uuid.New(), Deleted: &deleted}}
	failure := errors.New("UpdateSubnetInventory Failure")
	partial := temporal.NewNonRetryableApplicationError("subnet inventory partially applied", subnetActivity.PartialInventory, nil, events)

	for _, tc := range []struct {
		name       string
		result     []cwm.InventoryObjectLifecycleEvent
		err        error
		wantEvents []cwm.InventoryObjectLifecycleEvent
		attempts   int
	}{
		{name: "success reports committed events", result: events, wantEvents: events, attempts: 1},
		{name: "failed activity returns its error", err: failure, attempts: 2},
		{name: "partial page delivers committed events before returning its error", err: partial, wantEvents: events, attempts: 1},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var suite testsuite.WorkflowTestSuite
			env := suite.NewTestWorkflowEnvironment()
			t.Cleanup(func() { env.AssertExpectations(t) })
			var inventory subnetActivity.ManageSubnet
			var transitions subnetActivity.ManageSubnetLifecycleMetrics
			var metrics cwm.ManageInventoryMetrics
			siteID := uuid.New()

			env.OnActivity(inventory.UpdateSubnetsInDB, mock.Anything, siteID, mock.Anything).Return(tc.result, tc.err).Times(tc.attempts)
			env.OnActivity(transitions.RecordSubnetStatusTransitionMetrics, mock.Anything, siteID, tc.wantEvents).Return(nil).Once()
			env.OnActivity(metrics.RecordLatency, mock.Anything, siteID, "UpdateSubnetInventory", tc.err != nil, mock.Anything).Return(nil).Once()
			env.ExecuteWorkflow(UpdateSubnetInventory, siteID.String(), &corev1.SubnetInventory{})
			require.True(t, env.IsWorkflowCompleted())
			err := env.GetWorkflowError()
			if tc.err == nil {
				require.NoError(t, err)
				return
			}
			var applicationErr *temporal.ApplicationError
			require.ErrorAs(t, err, &applicationErr)
			require.Equal(t, tc.err.Error(), applicationErr.Error())
		})
	}
}
