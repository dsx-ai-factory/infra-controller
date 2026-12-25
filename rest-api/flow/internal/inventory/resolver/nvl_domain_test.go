// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package resolver

import (
	"context"
	"slices"
	"testing"
	"time"

	"github.com/google/uuid"
	"github.com/stretchr/testify/require"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/nicoapi"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/operation"
	identifier "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/Identifier"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/deviceinfo"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/devicetypes"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/inventoryobjects/component"
)

func TestResolveNVLDomainComponentTargets(t *testing.T) {
	// A Core-managed Domain's ID is its rack group ID.
	domainID := "group-01"
	// Domains created before string IDs keep their UUID text.
	uuidDomainID := uuid.New()
	computeUUID, switchUUID, shelfUUID := uuid.New(), uuid.New(), uuid.New()
	inventory := fakeComponentsByExternalID{
		{Type: devicetypes.ComponentTypeCompute, ComponentID: "machine-1", Info: deviceinfo.DeviceInfo{ID: computeUUID}},
		// A component of another type may share a member's external ID.
		{Type: devicetypes.ComponentTypeNVSwitch, ComponentID: "machine-1", Info: deviceinfo.DeviceInfo{ID: uuid.New()}},
		{Type: devicetypes.ComponentTypeNVSwitch, ComponentID: "switch-1", Info: deviceinfo.DeviceInfo{ID: switchUUID}},
		// A Flow component of another type must not stand in for a member.
		{Type: devicetypes.ComponentTypePowerShelf, ComponentID: "switch-2", Info: deviceinfo.DeviceInfo{ID: shelfUUID}},
	}
	members := []nicoapi.NVLinkDomainMember{
		{RackIndex: 0, SlotIndex: 1, ComponentType: "Compute"},
		{RackIndex: 0, SlotIndex: 2, ComponentType: "Switch"},
	}
	discovered := func(mutate func(*nicoapi.NVLinkDomain)) *nicoapi.NVLinkDomain {
		domain := &nicoapi.NVLinkDomain{
			ID:                domainID,
			Members:           members,
			ComputeMachineIDs: []string{"machine-1"},
			SwitchIDs:         []string{"switch-1"},
		}
		if mutate != nil {
			mutate(domain)
		}
		return domain
	}
	byID := identifier.Identifier{ExternalID: domainID}

	tests := []struct {
		name     string
		target   operation.NVLDomainTarget
		domain   *nicoapi.NVLinkDomain
		getErr   error
		noReader bool
		want     []operation.ComponentTarget
		wantCode codes.Code
		wantErr  string
	}{
		{
			name:   "resolves discovered members by Domain ID",
			target: operation.NVLDomainTarget{Identifier: byID},
			domain: discovered(nil),
			want:   []operation.ComponentTarget{{UUID: computeUUID}, {UUID: switchUUID}},
		},
		{
			name:   "a UUID names the Domain whose ID is that UUID's text",
			target: operation.NVLDomainTarget{Identifier: identifier.Identifier{ID: uuidDomainID}},
			domain: discovered(func(d *nicoapi.NVLinkDomain) { d.ID = uuidDomainID.String() }),
			want:   []operation.ComponentTarget{{UUID: computeUUID}, {UUID: switchUUID}},
		},
		{
			name:   "applies component type filter",
			target: operation.NVLDomainTarget{Identifier: byID, ComponentTypes: []devicetypes.ComponentType{devicetypes.ComponentTypeNVSwitch}},
			domain: discovered(nil),
			want:   []operation.ComponentTarget{{UUID: switchUUID}},
		},
		{
			name:     "rejects component types that match no member",
			target:   operation.NVLDomainTarget{Identifier: byID, ComponentTypes: []devicetypes.ComponentType{devicetypes.ComponentTypePowerShelf}},
			domain:   discovered(nil),
			wantCode: codes.InvalidArgument,
			wantErr:  "matches the requested component types",
		},
		{
			name:   "rejects a Domain whose members are not derived yet",
			target: operation.NVLDomainTarget{Identifier: byID},
			domain: discovered(func(d *nicoapi.NVLinkDomain) {
				d.Members, d.ComputeMachineIDs, d.SwitchIDs = nil, nil, nil
			}),
			wantCode: codes.FailedPrecondition,
			wantErr:  "has no members yet",
		},
		{
			name:     "rejects a name",
			target:   operation.NVLDomainTarget{Identifier: identifier.Identifier{Name: "domain-a"}},
			wantCode: codes.InvalidArgument,
		},
		{
			name:     "requires the NICo provider",
			target:   operation.NVLDomainTarget{Identifier: byID},
			noReader: true,
			wantCode: codes.Unavailable,
		},
		{
			name:     "preserves Core not found",
			target:   operation.NVLDomainTarget{Identifier: byID},
			getErr:   status.Error(codes.NotFound, "no domain"),
			wantCode: codes.NotFound,
		},
		{
			name:   "rejects a Domain being deleted",
			target: operation.NVLDomainTarget{Identifier: byID},
			domain: discovered(func(d *nicoapi.NVLinkDomain) {
				deleted := time.Now()
				d.DeletionRequestedAt = &deleted
			}),
			wantCode: codes.FailedPrecondition,
			wantErr:  "is being deleted",
		},
		{
			name:     "rejects an undiscovered member",
			target:   operation.NVLDomainTarget{Identifier: byID},
			domain:   discovered(func(d *nicoapi.NVLinkDomain) { d.SwitchIDs = nil }),
			wantCode: codes.FailedPrecondition,
			wantErr:  "has 0 of 1 NVSwitch members discovered",
		},
		{
			name:     "rejects a member Flow has not mirrored as that type",
			target:   operation.NVLDomainTarget{Identifier: byID},
			domain:   discovered(func(d *nicoapi.NVLinkDomain) { d.SwitchIDs = []string{"switch-2"} }),
			wantCode: codes.FailedPrecondition,
			wantErr:  "has 0 of 1 NVSwitch members discovered",
		},
		{
			name:   "rejects an unsupported member type",
			target: operation.NVLDomainTarget{Identifier: byID},
			domain: discovered(func(d *nicoapi.NVLinkDomain) {
				d.Members = append(d.Members, nicoapi.NVLinkDomainMember{ComponentType: "PowerShelf"})
			}),
			wantCode: codes.FailedPrecondition,
			wantErr:  `unsupported member type "PowerShelf"`,
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			var reader NVLinkDomainReader
			if !test.noReader {
				reader = fakeNVLinkDomainReader{domain: test.domain, err: test.getErr}
			}
			got, err := ResolveNVLDomainComponentTargets(
				context.Background(),
				reader,
				inventory,
				[]operation.NVLDomainTarget{test.target},
			)
			if test.wantCode != codes.OK {
				require.Error(t, err)
				require.Equal(t, test.wantCode, status.Code(err), err)
				require.ErrorContains(t, err, test.wantErr)
				require.Nil(t, got)
				return
			}
			require.NoError(t, err)
			require.ElementsMatch(t, test.want, got)
		})
	}
}

type fakeNVLinkDomainReader struct {
	domain *nicoapi.NVLinkDomain
	err    error
}

func (f fakeNVLinkDomainReader) GetNVLinkDomain(_ context.Context, id string) (*nicoapi.NVLinkDomain, error) {
	if f.err != nil {
		return nil, f.err
	}
	if f.domain == nil || f.domain.ID != id {
		return nil, status.Error(codes.NotFound, "no domain")
	}
	return f.domain, nil
}

type fakeComponentsByExternalID []component.Component

func (f fakeComponentsByExternalID) GetComponentsByExternalIDs(_ context.Context, ids []string) ([]*component.Component, error) {
	var found []*component.Component
	for i := range f {
		if slices.Contains(ids, f[i].ComponentID) {
			found = append(found, &f[i])
		}
	}
	return found, nil
}
