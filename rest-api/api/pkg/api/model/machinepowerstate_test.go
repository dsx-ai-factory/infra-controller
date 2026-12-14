// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"google.golang.org/protobuf/types/known/timestamppb"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

func TestAPIMachinePowerState_FromProto(t *testing.T) {
	observed := time.Date(2026, 12, 14, 10, 0, 0, 0, time.UTC)
	available := func(state corev1.PowerState) *corev1.ComponentPowerPolicy {
		return &corev1.ComponentPowerPolicy{
			Status: corev1.ComponentPowerPolicyStatus_COMPONENT_POWER_POLICY_STATUS_AVAILABLE,
			State:  &state,
		}
	}
	unchanged := APIMachinePowerState{Actual: APIPowerObservation{State: cutil.GetPtr[APIPowerState]("On")}}

	tests := []struct {
		name  string
		input *corev1.ComponentPowerDetails
		want  APIMachinePowerState
	}{
		{
			name:  "nil leaves the model unchanged",
			input: nil,
			want:  unchanged,
		},
		{
			name: "observed Off with stored Off policy",
			input: &corev1.ComponentPowerDetails{
				Actual: &corev1.ComponentPowerObservation{
					Outcome:    &corev1.ComponentPowerObservation_State{State: corev1.ComponentPowerState_COMPONENT_POWER_STATE_OFF},
					Source:     corev1.ComponentPowerSource_COMPONENT_POWER_SOURCE_REDFISH.Enum(),
					ObservedAt: timestamppb.New(observed),
				},
				Desired: available(corev1.PowerState_Off),
			},
			want: APIMachinePowerState{
				Actual: APIPowerObservation{
					State:    cutil.GetPtr[APIPowerState]("Off"),
					Source:   cutil.GetPtr[APIPowerSource]("Redfish"),
					Observed: &observed,
				},
				Desired: APIPowerPolicy{Status: "Available", State: cutil.GetPtr[APIPowerPolicyState]("Off")},
			},
		},
		{
			name: "failed read keeps the stored policy",
			input: &corev1.ComponentPowerDetails{
				Actual: &corev1.ComponentPowerObservation{
					Outcome: &corev1.ComponentPowerObservation_Error{Error: &corev1.ComponentPowerError{
						Code: corev1.ComponentPowerErrorCode_COMPONENT_POWER_ERROR_CODE_DISABLED,
					}},
				},
				Desired: available(corev1.PowerState_PowerManagerDisabled),
			},
			want: APIMachinePowerState{
				Actual:  APIPowerObservation{Error: cutil.GetPtr[APIPowerReadError]("Disabled")},
				Desired: APIPowerPolicy{Status: "Available", State: cutil.GetPtr[APIPowerPolicyState]("PowerManagerDisabled")},
			},
		},
		{
			name:  "missing sections are unsupported",
			input: &corev1.ComponentPowerDetails{},
			want: APIMachinePowerState{
				Actual:  APIPowerObservation{Error: cutil.GetPtr[APIPowerReadError]("Unsupported")},
				Desired: APIPowerPolicy{Status: "Unavailable", Error: cutil.GetPtr[APIPowerReadError]("Unsupported")},
			},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := unchanged
			got.FromProto(tt.input)
			assert.Equal(t, tt.want, got)
		})
	}
}
