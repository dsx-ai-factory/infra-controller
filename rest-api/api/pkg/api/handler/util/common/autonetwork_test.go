// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package common

import (
	"testing"

	"github.com/google/uuid"
	"github.com/stretchr/testify/assert"

	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

func TestFilterMachinesForAutoNetwork(t *testing.T) {
	siteID, vpcID := uuid.New(), uuid.New()
	vpc := &cdbm.Vpc{SiteID: siteID, ControllerVpcID: &vpcID}
	requested := &corev1.VpcId{Value: vpcID.String()}
	other := &corev1.VpcId{Value: uuid.NewString()}
	tests := []struct {
		name       string
		membership corev1.InstanceNetworkSegmentMembershipType
		binding    corev1.HostVpcBindingType
		vpcIDs     []*corev1.VpcId
		want       bool
	}{
		{
			name:       "shared segments",
			membership: corev1.InstanceNetworkSegmentMembershipType_STATIC,
			binding:    corev1.HostVpcBindingType_VPC_BINDING_ANY,
			want:       true,
		},
		{
			name:       "bound to requested VPC",
			membership: corev1.InstanceNetworkSegmentMembershipType_STATIC,
			binding:    corev1.HostVpcBindingType_VPC_BINDING_BOUND,
			vpcIDs:     []*corev1.VpcId{requested},
			want:       true,
		},
		{
			name:       "bound to a different VPC",
			membership: corev1.InstanceNetworkSegmentMembershipType_STATIC,
			binding:    corev1.HostVpcBindingType_VPC_BINDING_BOUND,
			vpcIDs:     []*corev1.VpcId{other},
		},
		{
			name:       "conflicting bindings include the requested VPC",
			membership: corev1.InstanceNetworkSegmentMembershipType_STATIC,
			binding:    corev1.HostVpcBindingType_VPC_BINDING_BOUND,
			vpcIDs:     []*corev1.VpcId{requested, other},
		},
		{
			name:       "no reported binding",
			membership: corev1.InstanceNetworkSegmentMembershipType_STATIC,
			binding:    corev1.HostVpcBindingType_VPC_BINDING_NONE,
		},
		{
			name:       "tenant configurable host",
			membership: corev1.InstanceNetworkSegmentMembershipType_TENANT_CONFIGURABLE,
			binding:    corev1.HostVpcBindingType_VPC_BINDING_ANY,
		},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			host := cdbm.Machine{SiteID: siteID, Metadata: &cdbm.SiteControllerMachine{Machine: &corev1.Machine{
				Status: &corev1.MachineStatus{InstanceNetworkRestrictions: &corev1.InstanceNetworkRestrictions{
					NetworkSegmentMembershipType: test.membership,
					VpcBinding:                   test.binding,
					BoundVpcIds:                  test.vpcIDs,
				}},
			}}}
			assert.Equal(t, test.want, len(FilterMachinesForAutoNetwork(vpc, []cdbm.Machine{host})) == 1)
		})
	}
}
