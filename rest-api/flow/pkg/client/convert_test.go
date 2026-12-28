// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package client

import (
	"testing"

	"github.com/stretchr/testify/assert"

	pb "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/proto/v1"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/types"
)

func TestRackFromProto(t *testing.T) {
	tests := []struct {
		name        string
		rack        *pb.Rack
		wantPhase   types.Phase
		wantDetails *types.RackOperationStatusDetails
	}{
		{
			name: "nil rack",
			rack: nil,
		},
		{
			name:      "rack without operation status",
			rack:      &pb.Rack{},
			wantPhase: types.PhaseUnknown,
		},
		{
			name: "rack with operation status",
			rack: &pb.Rack{
				OperationStatus:        pb.Phase_PHASE_DELETING,
				OperationStatusDetails: &pb.RackOperationStatusDetails{TrayCountsByType: &pb.TrayStatusCountsByType{NvSwitch: &pb.TrayStatusCounts{Deleting: 2}}},
			},
			wantPhase:   types.PhaseDeleting,
			wantDetails: &types.RackOperationStatusDetails{TrayCountsByType: types.TrayStatusCountsByType{NVSwitch: types.TrayStatusCounts{Deleting: 2}}},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := rackFromProto(tt.rack)
			if tt.rack == nil {
				assert.Nil(t, got)
				return
			}
			assert.Equal(t, tt.wantPhase, got.OperationStatus)
			assert.Equal(t, tt.wantDetails, got.OperationStatusDetails)
		})
	}
}

func TestRackToProto(t *testing.T) {
	tests := []struct {
		name string
		rack *types.Rack
	}{
		{
			name: "nil rack",
			rack: nil,
		},
		{
			name: "rack with operation status",
			rack: &types.Rack{OperationStatus: types.PhaseError, OperationStatusDetails: &types.RackOperationStatusDetails{TrayCountsByType: types.TrayStatusCountsByType{Compute: types.TrayStatusCounts{Error: 1}}}},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := rackToProto(tt.rack)
			if tt.rack == nil {
				assert.Nil(t, got)
				return
			}
			assert.Equal(t, pb.Phase_PHASE_UNKNOWN, got.GetOperationStatus())
			assert.Nil(t, got.GetOperationStatusDetails())
		})
	}
}
