// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package service

import (
	"context"
	"slices"

	"github.com/google/uuid"
	"github.com/rs/zerolog/log"
	"google.golang.org/grpc/status"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/converter/protobuf"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/devicetypes"
	pb "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/proto/v1"
)

// populateDerivedFields attaches Task-derived and Core NVLink Domain data to
// the returned racks and components.
func (rs *FlowServerImpl) populateDerivedFields(
	ctx context.Context,
	racks []*pb.Rack,
	components []*pb.Component,
) error {
	err := rs.populateTaskDerivedFields(ctx, racks, components)
	if err != nil {
		return err
	}
	return rs.populateNVLinkDomains(ctx, racks, components)
}

// domainMember identifies a Domain member tray among Flow components.
type domainMember struct {
	componentType devicetypes.ComponentType
	id            string
}

// populateComponentInfo attaches derived data to a component and its optional
// rack, reading Core NVLink Domains once so both report the same membership.
func (rs *FlowServerImpl) populateComponentInfo(
	ctx context.Context,
	comp *pb.Component,
	rack *pb.Rack,
) error {
	err := rs.populateTaskDerivedFields(ctx, nil, []*pb.Component{comp})
	if err != nil {
		return err
	}
	var racks []*pb.Rack
	if rack != nil {
		racks = []*pb.Rack{rack}
	}
	return rs.populateNVLinkDomains(ctx, racks, []*pb.Component{comp})
}

// populateNVLinkDomains sets the Core NVLink Domains of the returned racks and
// components. A component belongs to the Domain whose discovered members
// include it; a rack belongs to every Domain with a member in it. The fields
// stay empty without a Core client. Core Domain IDs are strings, so only the
// external ID fields carry them. Rack and component reads do not depend on
// Core: when Core cannot list Domains, the fields stay empty and the failure
// is logged.
func (rs *FlowServerImpl) populateNVLinkDomains(
	ctx context.Context,
	racks []*pb.Rack,
	components []*pb.Component,
) error {
	allComponents := slices.Clone(components)
	for _, r := range racks {
		if r != nil {
			allComponents = append(allComponents, r.GetComponents()...)
		}
	}
	for _, r := range racks {
		if r != nil {
			r.NvlDomainIds, r.NvlDomainExternalIds = nil, nil
		}
	}
	for _, c := range allComponents {
		if c != nil {
			c.NvlDomainId, c.NvlDomainExternalId = nil, nil
		}
	}
	if rs.nvLinkDomains == nil || (len(racks) == 0 && len(allComponents) == 0) {
		return nil
	}

	domains, err := rs.nvLinkDomains.GetNVLinkDomains(ctx)
	if err != nil {
		log.Warn().Str("grpc_status_code", status.Code(err).String()).Msg("NVLink Domain membership unavailable; returning racks and components without it")
		return nil
	}
	// Flow allows one external ID on components of different types, so a
	// member is matched on its type and ID together.
	memberDomain := make(map[domainMember]string)
	var memberIDs []string
	for _, domain := range domains {
		for _, id := range domain.ComputeMachineIDs {
			memberDomain[domainMember{devicetypes.ComponentTypeCompute, id}] = domain.ID
			memberIDs = append(memberIDs, id)
		}
		for _, id := range domain.SwitchIDs {
			memberDomain[domainMember{devicetypes.ComponentTypeNVSwitch, id}] = domain.ID
			memberIDs = append(memberIDs, id)
		}
	}

	for _, c := range allComponents {
		if c == nil {
			continue
		}
		id, ok := memberDomain[domainMember{protobuf.ComponentTypeFrom(c.GetType()), c.GetComponentId()}]
		if ok {
			c.NvlDomainExternalId = &id
		}
	}

	if len(racks) == 0 || len(memberDomain) == 0 {
		return nil
	}
	members, err := rs.inventoryManager.GetComponentsByExternalIDs(ctx, memberIDs)
	if err != nil {
		return err
	}
	rackDomains := make(map[uuid.UUID][]string)
	for _, member := range members {
		if member == nil || member.RackID == uuid.Nil {
			continue
		}
		domainID, ok := memberDomain[domainMember{member.Type, member.ComponentID}]
		if !ok {
			continue
		}
		if !slices.Contains(rackDomains[member.RackID], domainID) {
			rackDomains[member.RackID] = append(rackDomains[member.RackID], domainID)
		}
	}
	for _, r := range racks {
		if r == nil {
			continue
		}
		ids := rackDomains[protobuf.UUIDFrom(r.GetInfo().GetId())]
		slices.Sort(ids)
		r.NvlDomainExternalIds = append(r.NvlDomainExternalIds, ids...)
	}
	return nil
}
