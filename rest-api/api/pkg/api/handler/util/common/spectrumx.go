// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package common

import (
	"context"
	"net/http"

	"github.com/rs/zerolog/log"

	cam "github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	cdbp "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
)

// GetSpectrumXCapabilitiesForMachines reads the inventory projection used for
// eligibility. Scope by machine rather than Instance Type:
// every selected machine must independently satisfy all requested attachments.
func GetSpectrumXCapabilitiesForMachines(ctx context.Context, tx *cdb.Tx, dbSession *cdb.Session, machineIDs []string) (map[string][]cdbm.MachineCapability, error) {
	byMachineID := make(map[string][]cdbm.MachineCapability)
	if len(machineIDs) == 0 {
		return byMachineID, nil
	}
	capabilities, _, err := cdbm.NewMachineCapabilityDAO(dbSession).GetAll(ctx, tx, cdbm.MachineCapabilityFilterInput{
		MachineIDs:     machineIDs,
		CapabilityType: cdb.GetTypedStrPtr(cdbm.MachineCapabilityTypeNetwork),
		DeviceType:     cdb.GetTypedStrPtr(cdbm.MachineCapabilityDeviceTypeSpectrumX),
	}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
	if err != nil {
		return nil, err
	}
	for _, capability := range capabilities {
		if capability.MachineID != nil {
			byMachineID[*capability.MachineID] = append(byMachineID[*capability.MachineID], capability)
		}
	}
	return byMachineID, nil
}

// FilterMachinesBySpectrumXAttachments preserves candidate order and retains only
// machines satisfying every attachment using the caller's inventory transaction.
// An empty attachment list leaves candidates unchanged without querying capabilities.
func FilterMachinesBySpectrumXAttachments(ctx context.Context, tx *cdb.Tx, dbSession *cdb.Session, machines []cdbm.Machine, attachments []cam.APISpectrumXAttachmentCreateOrUpdateRequest) ([]cdbm.Machine, error) {
	if len(attachments) == 0 {
		return machines, nil
	}
	machineIDs := make([]string, len(machines))
	for i, machine := range machines {
		machineIDs[i] = machine.ID
	}
	capabilities, err := GetSpectrumXCapabilitiesForMachines(ctx, tx, dbSession, machineIDs)
	if err != nil {
		return nil, err
	}
	compatible := make([]cdbm.Machine, 0, len(machines))
	for _, machine := range machines {
		if cam.ValidateSpectrumXAttachmentsForMachine(capabilities[machine.ID], attachments) == nil {
			compatible = append(compatible, machine)
		}
	}
	return compatible, nil
}

// ValidateMachineSpectrumXAttachments checks one already-authorized machine
// against persisted capabilities. Core remains authoritative at allocation time
// because the inventory projection can lag behind hardware changes.
func ValidateMachineSpectrumXAttachments(ctx context.Context, tx *cdb.Tx, dbSession *cdb.Session, machineID string, attachments []cam.APISpectrumXAttachmentCreateOrUpdateRequest) *cutil.APIError {
	if len(attachments) == 0 {
		return nil
	}
	capabilities, err := GetSpectrumXCapabilitiesForMachines(ctx, tx, dbSession, []string{machineID})
	if err != nil {
		log.Ctx(ctx).Error().Err(err).Msg("failed to retrieve Machine SpectrumX Capabilities from DB")
		return cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve SpectrumX Capabilities for Machine", nil)
	}
	err = cam.ValidateSpectrumXAttachmentsForMachine(capabilities[machineID], attachments)
	if err != nil {
		return cutil.NewAPIError(http.StatusBadRequest, "Machine cannot satisfy SpectrumX attachments", err)
	}
	return nil
}
