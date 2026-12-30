// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package nicoapi

import (
	"context"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"google.golang.org/grpc"
	"google.golang.org/protobuf/types/known/timestamppb"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// domainForgeClient serves a Domain ID list that includes one ID the detail
// lookup omits, as when Core finishes removing a Domain between the calls.
type domainForgeClient struct {
	corev1.ForgeClient
	domains   []*corev1.NvLinkDomain
	removed   string
	deadlines []time.Time
	batches   [][]string
}

func (c *domainForgeClient) recordDeadline(ctx context.Context) {
	deadline, ok := ctx.Deadline()
	if ok {
		c.deadlines = append(c.deadlines, deadline)
	}
}

func (c *domainForgeClient) Version(ctx context.Context, _ *corev1.VersionRequest, _ ...grpc.CallOption) (*corev1.BuildInfo, error) {
	c.recordDeadline(ctx)
	return &corev1.BuildInfo{RuntimeConfig: &corev1.RuntimeConfig{MaxFindByIds: 1}}, nil
}

func (c *domainForgeClient) FindNvLinkDomainIds(ctx context.Context, _ *corev1.NvLinkDomainSearchFilter, _ ...grpc.CallOption) (*corev1.NvLinkDomainIdList, error) {
	c.recordDeadline(ctx)
	time.Sleep(10 * time.Millisecond)
	ids := []*corev1.UUID{{Value: c.removed}}
	for _, domain := range c.domains {
		ids = append(ids, domain.GetId())
	}
	return &corev1.NvLinkDomainIdList{Ids: ids}, nil
}

func (c *domainForgeClient) FindNvLinkDomainsByIds(ctx context.Context, request *corev1.NvLinkDomainsByIdsRequest, _ ...grpc.CallOption) (*corev1.NvLinkDomainList, error) {
	c.recordDeadline(ctx)
	var batch []string
	var found []*corev1.NvLinkDomain
	for _, id := range request.GetIds() {
		batch = append(batch, id.GetValue())
		for _, domain := range c.domains {
			if domain.GetId().GetValue() == id.GetValue() {
				found = append(found, domain)
			}
		}
	}
	c.batches = append(c.batches, batch)
	return &corev1.NvLinkDomainList{Domains: found}, nil
}

func coreMember(slot uint32, componentType string) *corev1.NvLinkDomainMember {
	rack := uint32(1)
	return &corev1.NvLinkDomainMember{RackIndex: &rack, SlotIndex: &slot, ComponentType: componentType}
}

func coreDomain(id string) *corev1.NvLinkDomain {
	return &corev1.NvLinkDomain{
		Id:          &corev1.UUID{Value: id},
		RackGroupId: &corev1.RackGroupId{Id: "group-a"},
		Members:     []*corev1.NvLinkDomainMember{coreMember(0, "Compute"), coreMember(1, "Compute"), coreMember(2, "Switch")},
	}
}

func TestGrpcClient_GetNVLinkDomains(t *testing.T) {
	t.Run("omits Domains removed during read", func(t *testing.T) {
		kept := "group-a"
		forgeClient := &domainForgeClient{domains: []*corev1.NvLinkDomain{coreDomain(kept)}, removed: "group-b"}
		client := &grpcClient{gclient: newBatchingForgeClient(forgeClient), grpcTimeout: time.Minute}

		domains, err := client.GetNVLinkDomains(t.Context())
		require.NoError(t, err)
		require.Len(t, domains, 1)
		assert.Equal(t, kept, domains[0].ID)
		// Core's max_find_by_ids of one splits the detail read into batches.
		assert.Equal(t, [][]string{{forgeClient.removed}, {kept}}, forgeClient.batches)
		// The ID list and the detail read each get their own timeout.
		require.Len(t, forgeClient.deadlines, 4)
		assert.Greater(t, forgeClient.deadlines[1].Sub(forgeClient.deadlines[0]), 5*time.Millisecond)
	})
}

func TestNVLinkDomainFromCore(t *testing.T) {
	// A Core-managed Domain's ID is its rack group ID.
	id := "group-a"
	deleted := time.Date(2026, 12, 1, 0, 0, 0, 0, time.UTC)
	ptr := func(s string) *string { return &s }
	lifecycle := func(state string, reason *corev1.ControllerStateReason) *corev1.NvLinkDomainStatus {
		return &corev1.NvLinkDomainStatus{
			Lifecycle: &corev1.LifecycleStatus{State: state, Version: "V2-T1", StateReason: reason},
			// Slot 1 is undiscovered.
			DiscoveredMembers: []*corev1.NvLinkDomainDiscoveredMember{
				{Member: coreMember(0, "Compute"), Tray: &corev1.NvLinkDomainDiscoveredMember_MachineId{MachineId: &corev1.MachineId{Id: "host-1"}}},
				{Member: coreMember(2, "Switch"), Tray: &corev1.NvLinkDomainDiscoveredMember_SwitchId{SwitchId: &corev1.SwitchId{Id: "switch-1"}}},
			},
		}
	}

	tests := []struct {
		name      string
		mutate    func(*corev1.NvLinkDomain)
		wantState *string
		wantError *string
		wantErr   string
	}{
		{name: "declaration without lifecycle", mutate: func(*corev1.NvLinkDomain) {}},
		{
			name: "nested state keeps its tag",
			mutate: func(d *corev1.NvLinkDomain) {
				d.Status = lifecycle(`{"state":"maintenance","maintenance_state":{}}`, nil)
			},
			wantState: ptr("maintenance"),
		},
		{
			name: "error state reports its cause",
			mutate: func(d *corev1.NvLinkDomain) {
				d.Status = lifecycle(`{"state":"error","cause":"fabric down"}`, &corev1.ControllerStateReason{Outcome: corev1.ControllerStateOutcome_ERROR, OutcomeMsg: ptr("handler failed")})
			},
			wantState: ptr("error"),
			wantError: ptr("fabric down"),
		},
		{
			name: "failed controller run reports its message",
			mutate: func(d *corev1.NvLinkDomain) {
				d.Status = lifecycle(`{"state":"discovering"}`, &corev1.ControllerStateReason{Outcome: corev1.ControllerStateOutcome_ERROR, OutcomeMsg: ptr("member missing")})
			},
			wantState: ptr("discovering"),
			wantError: ptr("member missing"),
		},
		{
			name: "waiting controller run is not an error",
			mutate: func(d *corev1.NvLinkDomain) {
				d.Status = lifecycle(`{"state":"discovering"}`, &corev1.ControllerStateReason{Outcome: corev1.ControllerStateOutcome_WAIT, OutcomeMsg: ptr("waiting")})
			},
			wantState: ptr("discovering"),
		},
		{name: "blank ID", mutate: func(d *corev1.NvLinkDomain) { d.Id = &corev1.UUID{Value: " "} }, wantErr: "invalid ID"},
		{name: "missing rack group", mutate: func(d *corev1.NvLinkDomain) { d.RackGroupId = nil }, wantErr: "no rack group"},
		{name: "incomplete member", mutate: func(d *corev1.NvLinkDomain) { d.Members[0].SlotIndex = nil }, wantErr: "incomplete member"},
		{name: "invalid state", mutate: func(d *corev1.NvLinkDomain) { d.Status = lifecycle("ready", nil) }, wantErr: "invalid lifecycle state"},
		{
			name: "tray at undeclared position",
			mutate: func(d *corev1.NvLinkDomain) {
				d.Status = lifecycle(`{"state":"ready"}`, nil)
				d.Status.DiscoveredMembers[0].Member = coreMember(9, "Compute")
			},
			wantErr: "undeclared position",
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			domain := coreDomain(id)
			domain.Deleted = timestamppb.New(deleted)
			tc.mutate(domain)
			got, err := nvLinkDomainFromCore(domain)
			if tc.wantErr != "" {
				require.ErrorContains(t, err, tc.wantErr)
				return
			}
			require.NoError(t, err)
			assert.Equal(t, id, got.ID)
			assert.Equal(t, "group-a", got.RackGroupID)
			assert.Equal(t, &deleted, got.DeletionRequestedAt)
			assert.Equal(t, tc.wantState, got.LifecycleState)
			assert.Equal(t, tc.wantError, got.LifecycleError)
			if tc.wantState == nil {
				// No status yet means no discovered members.
				assert.Equal(t, []NVLinkDomainMember{
					{RackIndex: 1, SlotIndex: 0, ComponentType: "Compute"},
					{RackIndex: 1, SlotIndex: 1, ComponentType: "Compute"},
					{RackIndex: 1, SlotIndex: 2, ComponentType: "Switch"},
				}, got.Members)
				assert.Equal(t, []string{}, got.ComputeMachineIDs)
				assert.Equal(t, []string{}, got.SwitchIDs)
				return
			}
			assert.Equal(t, []NVLinkDomainMember{
				{RackIndex: 1, SlotIndex: 0, ComponentType: "Compute", ComponentID: ptr("host-1")},
				{RackIndex: 1, SlotIndex: 1, ComponentType: "Compute"},
				{RackIndex: 1, SlotIndex: 2, ComponentType: "Switch", ComponentID: ptr("switch-1")},
			}, got.Members)
			assert.Equal(t, []string{"host-1"}, got.ComputeMachineIDs)
			assert.Equal(t, []string{"switch-1"}, got.SwitchIDs)
		})
	}
}
