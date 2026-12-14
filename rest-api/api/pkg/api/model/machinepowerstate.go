// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	flowv1 "github.com/NVIDIA/infra-controller/rest-api/proto/flow/gen/v1"
)

// APIMachinePowerState is a Machine's live power observation and its stored power policy.
type APIMachinePowerState struct {
	// Actual is the live hardware observation, or why it failed.
	Actual APIPowerObservation `json:"actual"`
	// Desired is the stored power policy, read independently of the hardware.
	Desired APIPowerPolicy `json:"desired"`
}

// FromProto sets both sections from Core's power details; nil leaves the model unchanged.
// Core's values are wrapped as Flow results so tray and Machine reads share one mapping.
func (s *APIMachinePowerState) FromProto(p *corev1.ComponentPowerDetails) {
	if p == nil {
		return
	}

	var actual *flowv1.PowerActualDetails
	if p.Actual != nil {
		actual = &flowv1.PowerActualDetails{Result: &flowv1.PowerActualDetails_Value{Value: p.Actual}}
	}
	var desired *flowv1.PowerDesiredDetails
	if p.Desired != nil {
		desired = &flowv1.PowerDesiredDetails{Result: &flowv1.PowerDesiredDetails_Value{Value: p.Desired}}
	}

	s.Actual.FromProto(actual)
	s.Desired.FromProto(desired)
}
