// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	validation "github.com/go-ozzo/ozzo-validation/v4"
	validationis "github.com/go-ozzo/ozzo-validation/v4/is"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// APIDpuMachinePowerUpdateRequest is the request body for PATCH /dpu/:id/power.
// It is the Machine power control request plus the DPU Machine's Site.
type APIDpuMachinePowerUpdateRequest struct {
	APIMachinePowerControlRequest
	// SiteID is the ID of the Site the DPU Machine belongs to
	SiteID string `json:"siteId"`
	// DpuMachineID is the DPU Machine ID from the URL path, set by the handler
	DpuMachineID string `json:"-"`
}

// Validate checks the Site ID, then the Machine power control fields.
func (admpur *APIDpuMachinePowerUpdateRequest) Validate() error {
	err := validation.ValidateStruct(admpur,
		validation.Field(&admpur.SiteID,
			validation.Required.Error(validationErrorValueRequired),
			validationis.UUID.Error(validationErrorInvalidUUID),
		),
	)
	if err != nil {
		return err
	}
	return admpur.APIMachinePowerControlRequest.Validate()
}

// ToProto converts the request to the Core power control request for the DPU Machine.
func (admpur *APIDpuMachinePowerUpdateRequest) ToProto() *corev1.AdminPowerControlRequest {
	return admpur.APIMachinePowerControlRequest.ToProto(admpur.DpuMachineID)
}
