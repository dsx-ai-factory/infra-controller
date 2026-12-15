// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package common

import (
	"context"
	"net/netip"
	"slices"

	"github.com/google/uuid"
	tclient "go.temporal.io/sdk/client"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// AutoNetworkPlacement holds the site and Core VPC for automatic HostInband placement.
type AutoNetworkPlacement struct {
	Client tclient.Client
	SiteID uuid.UUID
	VpcID  uuid.UUID
}

// FilterMachines preserves the order of candidates whose HostInband inventory can
// satisfy automatic address allocation. Core revalidates the selected machine on create.
func (p *AutoNetworkPlacement) FilterMachines(ctx context.Context, machines []cdbm.Machine) ([]cdbm.Machine, *cutil.APIError) {
	ctx, cancel := context.WithTimeout(ctx, cutil.WorkflowContextTimeout)
	defer cancel()

	machineIDs := make([]*corev1.MachineId, 0, len(machines))
	for _, machine := range machines {
		if machine.SiteID == p.SiteID {
			machineIDs = append(machineIDs, &corev1.MachineId{Id: machine.ID})
		}
	}

	var segmentIDs []*corev1.NetworkSegmentId
	seenSegments := make(map[string]bool)
	hostStatuses := make(map[string]*corev1.MachineStatus)
	// Machine replies include hardware inventory. Bound the number carried in
	// each Temporal payload and share one wait deadline across the reads.
	for ids := range slices.Chunk(machineIDs, 20) {
		var result corev1.MachineList
		apiErr := ExecuteCoreGRPC(ctx, p.Client, corev1.Forge_FindMachinesByIds_FullMethodName,
			&corev1.MachinesByIdsRequest{MachineIds: ids}, &result, "")
		if apiErr != nil {
			return nil, apiErr
		}
		for _, machine := range result.GetMachines() {
			status := machine.GetStatus()
			restrictions := status.GetInstanceNetworkRestrictions()
			segments := restrictions.GetNetworkSegmentIds()
			if len(status.GetAssociatedDpuMachineIds()) > 0 ||
				restrictions.GetNetworkSegmentMembershipType() != corev1.InstanceNetworkSegmentMembershipType_STATIC ||
				len(segments) == 0 {
				continue
			}
			hostStatuses[machine.GetId().GetId()] = status
			for _, segment := range segments {
				if !seenSegments[segment.GetValue()] {
					seenSegments[segment.GetValue()] = true
					segmentIDs = append(segmentIDs, segment)
				}
			}
		}
	}

	prefixesBySegment := make(map[string][]netip.Prefix, len(segmentIDs))
	for ids := range slices.Chunk(segmentIDs, 100) {
		var result corev1.NetworkSegmentList
		apiErr := ExecuteCoreGRPC(ctx, p.Client, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName,
			&corev1.NetworkSegmentsByIdsRequest{NetworkSegmentsIds: ids}, &result, "")
		if apiErr != nil {
			return nil, apiErr
		}
		for _, segment := range result.GetNetworkSegments() {
			config := segment.GetConfig()
			boundVpc := config.GetVpcId().GetValue()
			if config.GetSegmentType() != corev1.NetworkSegmentType_HOST_INBAND ||
				segment.GetStatus().GetTenantState() != corev1.TenantState_READY ||
				(boundVpc != "" && boundVpc != p.VpcID.String()) {
				continue
			}
			for _, network := range config.GetPrefixes() {
				prefix, err := netip.ParsePrefix(network.GetPrefix())
				if err == nil {
					id := segment.GetId().GetValue()
					prefixesBySegment[id] = append(prefixesBySegment[id], prefix)
				}
			}
		}
	}

	compatible := make([]cdbm.Machine, 0, len(hostStatuses))
	for _, machine := range machines {
		status := hostStatuses[machine.ID]
		if status != nil && hasAutoNetworkAddresses(status, prefixesBySegment) {
			compatible = append(compatible, machine)
		}
	}
	return compatible, nil
}

func hasAutoNetworkAddresses(status *corev1.MachineStatus, prefixesBySegment map[string][]netip.Prefix) bool {
	interfacesBySegment := make(map[string][]*corev1.MachineInterface)
	for _, iface := range status.GetInterfaces() {
		if iface.GetInterfaceType() != corev1.InterfaceType_INTERFACE_TYPE_BMC {
			id := iface.GetSegmentId().GetValue()
			interfacesBySegment[id] = append(interfacesBySegment[id], iface)
		}
	}

	// Core binds every HostInband segment on the host. It needs one interface
	// per segment and at least one address in a configured prefix per interface.
	for _, segment := range status.GetInstanceNetworkRestrictions().GetNetworkSegmentIds() {
		id := segment.GetValue()
		interfaces := interfacesBySegment[id]
		if len(interfaces) != 1 {
			return false
		}
		matchesPrefix := slices.ContainsFunc(interfaces[0].GetAddress(), func(address string) bool {
			addr, err := netip.ParseAddr(address)
			return err == nil && slices.ContainsFunc(prefixesBySegment[id], func(prefix netip.Prefix) bool {
				return prefix.Contains(addr)
			})
		})
		if !matchesPrefix {
			return false
		}
	}
	return true
}
