// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package common

import (
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// FilterMachinesForAutoNetwork preserves the order of hosts compatible with the
// REST inventory. Core revalidates the selected host on create.
func FilterMachinesForAutoNetwork(vpc *cdbm.Vpc, machines []cdbm.Machine) []cdbm.Machine {
	vpcID := vpc.ControllerVpcID.String()
	compatible := make([]cdbm.Machine, 0, len(machines))
	for _, machine := range machines {
		if machine.SiteID != vpc.SiteID || machine.IsMissingOnSite || machine.Metadata == nil {
			continue
		}
		restrictions := machine.Metadata.GetStatus().GetInstanceNetworkRestrictions()
		if restrictions.GetNetworkSegmentMembershipType() != corev1.InstanceNetworkSegmentMembershipType_STATIC {
			continue
		}
		switch restrictions.GetVpcBinding() {
		case corev1.HostVpcBindingType_VPC_BINDING_ANY:
			// All HostInband segments are shared across Flat VPCs.
		case corev1.HostVpcBindingType_VPC_BINDING_BOUND:
			// Allocation uses every HostInband segment, so all bindings must agree.
			boundVpcIDs := restrictions.GetBoundVpcIds()
			if len(boundVpcIDs) != 1 || boundVpcIDs[0].GetValue() != vpcID {
				continue
			}
		default:
			continue
		}
		compatible = append(compatible, machine)
	}
	return compatible
}
