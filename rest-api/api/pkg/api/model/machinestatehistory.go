// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"time"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// APIMachineStateHistoryRecord is one lifecycle state a Machine entered.
type APIMachineStateHistoryRecord struct {
	// State is the JSON-encoded lifecycle state, including its nested step.
	State string `json:"state"`
	// Version identifies the state change and increases with each one.
	Version string `json:"version"`
	// Entered is when the Machine entered the state.
	Entered *time.Time `json:"entered"`
}

// FromProto sets the record from Core's state change; nil leaves it unchanged.
func (r *APIMachineStateHistoryRecord) FromProto(p *corev1.MachineEvent) {
	if p == nil {
		return
	}

	r.State = p.GetEvent()
	r.Version = p.GetVersion()
	r.Entered = nil
	if p.GetTime() != nil {
		entered := p.GetTime().AsTime()
		r.Entered = &entered
	}
}
