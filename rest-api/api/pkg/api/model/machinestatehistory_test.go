// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"google.golang.org/protobuf/types/known/timestamppb"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

func TestAPIMachineStateHistoryRecord_FromProto(t *testing.T) {
	entered := time.Date(2026, 12, 17, 11, 26, 2, 0, time.UTC)
	existing := APIMachineStateHistoryRecord{State: "old", Version: "V1", Entered: &entered}

	tests := []struct {
		name  string
		input *corev1.MachineEvent
		want  APIMachineStateHistoryRecord
	}{
		{name: "nil leaves the record unchanged", input: nil, want: existing},
		{
			name:  "all fields",
			input: &corev1.MachineEvent{Event: `{"state": "ready"}`, Version: "V2", Time: timestamppb.New(entered)},
			want:  APIMachineStateHistoryRecord{State: `{"state": "ready"}`, Version: "V2", Entered: &entered},
		},
		{
			name:  "missing time clears the old one",
			input: &corev1.MachineEvent{Event: `{"state": "ready"}`, Version: "V2"},
			want:  APIMachineStateHistoryRecord{State: `{"state": "ready"}`, Version: "V2"},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := existing
			got.FromProto(tt.input)
			assert.Equal(t, tt.want, got)
		})
	}
}
