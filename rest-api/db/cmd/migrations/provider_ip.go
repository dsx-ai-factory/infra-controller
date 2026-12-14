// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"net/netip"

	"github.com/google/uuid"
	"github.com/uptrace/bun"
	"github.com/urfave/cli/v2"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"

	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

type providerIPExport struct {
	SiteID uuid.UUID        `json:"siteId"`
	Calls  []providerIPCall `json:"calls"`
}

type providerIPCall struct {
	Method  string          `json:"method"`
	Request json.RawMessage `json:"request"`
}

func (export *providerIPExport) appendCall(method string, request proto.Message) error {
	payload, err := protojson.Marshal(request)
	if err != nil {
		return err
	}
	export.Calls = append(export.Calls, providerIPCall{Method: method, Request: payload})
	return nil
}

func providerIPExportCommand(session *db.Session) *cli.Command {
	return &cli.Command{
		Name:        "export-provider-ip-allocations",
		Usage:       "print ordered Core source registration and grant import requests for one Site",
		Description: "Exports live provider IP Blocks and their live child bindings from one REST database snapshot. Each calls[].request is protobuf JSON for its method. An empty Site returns an empty calls list. Quiesce allocation and child changes before taking the cutover snapshot. Core can bind Subnets through IPv4 grants only. Resolve any child marked missing on its Site before exporting.",
		Flags:       []cli.Flag{&cli.StringFlag{Name: "site", Usage: "REST Site UUID", Required: true}},
		Action: func(c *cli.Context) error {
			siteID, err := uuid.Parse(c.String("site"))
			if err != nil || siteID == uuid.Nil {
				return fmt.Errorf("invalid Site UUID %q", c.String("site"))
			}
			export, err := db.WithTxResultOpts(c.Context, session, &sql.TxOptions{ReadOnly: true, Isolation: sql.LevelRepeatableRead}, func(tx *db.Tx) (*providerIPExport, error) {
				site, err := model.NewSiteDAO(session).GetByID(c.Context, tx, siteID, nil, false, false)
				if err != nil {
					return nil, fmt.Errorf("read Site %s: %w", siteID, err)
				}
				return exportProviderIPAllocations(c.Context, tx.GetBunTx(), site)
			})
			if err != nil {
				return err
			}
			return json.NewEncoder(c.App.Writer).Encode(export)
		},
	}
}

func exportProviderIPAllocations(ctx context.Context, tx *bun.Tx, site *model.Site) (*providerIPExport, error) {
	export := &providerIPExport{SiteID: site.ID, Calls: []providerIPCall{}}
	var blocks []model.IPBlock
	err := tx.NewSelect().Model(&blocks).Where("ipb.site_id = ? AND ipb.managed", site.ID).Order("ipb.id").Scan(ctx)
	if err != nil {
		return nil, err
	}
	byID := make(map[uuid.UUID]*model.IPBlock, len(blocks))
	prefixes := make(map[uuid.UUID]netip.Prefix, len(blocks))
	for i := range blocks {
		block := &blocks[i]
		if block.InfrastructureProviderID != site.InfrastructureProviderID {
			return nil, fmt.Errorf("IP Block %s belongs to a different provider than Site %s", block.ID, site.ID)
		}
		prefix, err := netip.ParsePrefix(fmt.Sprintf("%s/%d", block.Prefix, block.PrefixLength))
		if err != nil {
			return nil, fmt.Errorf("IP Block %s: %w", block.ID, err)
		}
		if prefix != prefix.Masked() || prefix.Addr().Is4In6() {
			return nil, fmt.Errorf("invalid network CIDR %s on IP Block %s", prefix, block.ID)
		}
		byID[block.ID] = block
		prefixes[block.ID] = prefix
		if block.TenantID != nil {
			continue
		}
		if block.SitePrefixID == nil && block.Status == model.IPBlockStatusDeleting {
			return nil, fmt.Errorf("cannot export IP Block %s: status is %s and its SitePrefix is absent; registering a manual source would allow new allocations", block.ID, block.Status)
		}
		source := &corev1.RegisterProviderIpSourceRequest{Id: &corev1.UUID{Value: block.ID.String()}, Prefix: prefix.String()}
		switch block.RoutingType {
		case model.IPBlockRoutingTypePublic:
			source.RoutingType = corev1.ProviderIpRoutingType_PROVIDER_IP_ROUTING_TYPE_PUBLIC
		case model.IPBlockRoutingTypeDatacenterOnly:
			source.RoutingType = corev1.ProviderIpRoutingType_PROVIDER_IP_ROUTING_TYPE_DATACENTER_ONLY
		default:
			return nil, fmt.Errorf("IP Block %s has unknown routing type %q", block.ID, block.RoutingType)
		}
		if block.SitePrefixID != nil {
			source.SitePrefixId = &corev1.SitePrefixId{Value: block.SitePrefixID.String()}
		}
		err = export.appendCall(corev1.Forge_RegisterProviderIpSource_FullMethodName, source)
		if err != nil {
			return nil, err
		}
	}

	allocations, grants, err := readProviderIPGrants(ctx, tx, site, byID, prefixes)
	if err != nil {
		return nil, err
	}
	var grantIDs []uuid.UUID
	for _, block := range blocks {
		if block.TenantID == nil {
			continue
		}
		if grants[block.ID] == nil {
			return nil, fmt.Errorf("tenant IP Block %s has no live Allocation Constraint", block.ID)
		}
		grantIDs = append(grantIDs, block.ID)
	}
	if len(grantIDs) == 0 {
		return export, nil
	}
	err = readProviderIPChildren(ctx, tx, site.ID, grantIDs, byID, grants)
	if err != nil {
		return nil, err
	}
	err = export.appendCall(corev1.Forge_ImportProviderIpAllocations_FullMethodName, &corev1.ImportProviderIpAllocationsRequest{Allocations: allocations})
	return export, err
}

func readProviderIPGrants(ctx context.Context, tx *bun.Tx, site *model.Site, byID map[uuid.UUID]*model.IPBlock, prefixes map[uuid.UUID]netip.Prefix) ([]*corev1.CreateProviderIpAllocationRequest, map[uuid.UUID]*corev1.ProviderIpGrantRequest, error) {
	var constraints []model.AllocationConstraint
	err := tx.NewSelect().Model(&constraints).Relation("Allocation.Tenant").
		Where("allocation.site_id = ? AND ac.resource_type = ?", site.ID, model.AllocationResourceTypeIPBlock).
		Order("ac.allocation_id", "ac.id").Scan(ctx)
	if err != nil {
		return nil, nil, err
	}
	var allocations []*corev1.CreateProviderIpAllocationRequest
	grantOwners := make(map[string]*corev1.CreateProviderIpAllocationRequest)
	grants := make(map[uuid.UUID]*corev1.ProviderIpGrantRequest)
	for _, constraint := range constraints {
		allocation := constraint.Allocation
		parent := byID[constraint.ResourceTypeID]
		switch {
		case parent == nil:
			return nil, nil, fmt.Errorf("constraint %s: source IP Block %s is absent from the live provider blocks on Site %s", constraint.ID, constraint.ResourceTypeID, site.ID)
		case constraint.DerivedResourceID == nil:
			return nil, nil, fmt.Errorf("constraint %s: derived_resource_id is missing", constraint.ID)
		case allocation.Tenant == nil:
			return nil, nil, fmt.Errorf("constraint %s: Allocation %s refers to missing tenant %s", constraint.ID, allocation.ID, allocation.TenantID)
		case allocation.Tenant.Org == "":
			return nil, nil, fmt.Errorf("constraint %s: tenant %s has no organization ID", constraint.ID, allocation.TenantID)
		case allocation.InfrastructureProviderID != site.InfrastructureProviderID:
			return nil, nil, fmt.Errorf("constraint %s: Allocation %s has provider %s, Site %s has provider %s", constraint.ID, allocation.ID, allocation.InfrastructureProviderID, site.ID, site.InfrastructureProviderID)
		}

		id := *constraint.DerivedResourceID
		child := byID[id]
		switch {
		case child == nil:
			return nil, nil, fmt.Errorf("constraint %s: derived IP Block %s is absent from the live provider blocks on Site %s", constraint.ID, id, site.ID)
		case child.TenantID == nil:
			return nil, nil, fmt.Errorf("constraint %s: derived IP Block %s has no tenant", constraint.ID, id)
		case *child.TenantID != allocation.TenantID:
			return nil, nil, fmt.Errorf("constraint %s: grant %s belongs to tenant %s, Allocation %s belongs to tenant %s", constraint.ID, id, *child.TenantID, allocation.ID, allocation.TenantID)
		case grants[id] != nil:
			return nil, nil, fmt.Errorf("constraint %s: grant %s is already derived by constraint %s", constraint.ID, id, grants[id].ConstraintId.Value)
		case child.RoutingType != parent.RoutingType:
			return nil, nil, fmt.Errorf("constraint %s: grant %s has routing type %q, source %s has %q", constraint.ID, id, child.RoutingType, parent.ID, parent.RoutingType)
		case child.PrefixLength != constraint.ConstraintValue:
			return nil, nil, fmt.Errorf("constraint %s: grant %s has prefix length /%d, expected /%d", constraint.ID, id, child.PrefixLength, constraint.ConstraintValue)
		case !parent.ContainsPrefix(prefixes[id]):
			return nil, nil, fmt.Errorf("constraint %s: grant %s prefix %s falls outside source %s prefix %s", constraint.ID, id, prefixes[id], parent.ID, prefixes[parent.ID])
		}
		grant := &corev1.ProviderIpGrantRequest{
			Id:           &corev1.UUID{Value: id.String()},
			SourceId:     &corev1.UUID{Value: parent.ID.String()},
			ConstraintId: &corev1.UUID{Value: constraint.ID.String()},
			Selection:    &corev1.ProviderPrefixSelection{Value: &corev1.ProviderPrefixSelection_ExactPrefix{ExactPrefix: prefixes[id].String()}},
		}
		if len(allocations) == 0 || allocations[len(allocations)-1].AllocationId.Value != allocation.ID.String() {
			allocations = append(allocations, &corev1.CreateProviderIpAllocationRequest{
				AllocationId: &corev1.UUID{Value: allocation.ID.String()}, TenantOrganizationId: allocation.Tenant.Org,
			})
		}
		request := allocations[len(allocations)-1]
		request.Grants = append(request.Grants, grant)
		grantOwners[id.String()] = request
		grants[id] = grant
	}
	ordered, err := orderProviderIPAllocations(allocations, grantOwners)
	return ordered, grants, err
}

func readProviderIPChildren(ctx context.Context, tx *bun.Tx, siteID uuid.UUID, grantIDs []uuid.UUID, byID map[uuid.UUID]*model.IPBlock, grants map[uuid.UUID]*corev1.ProviderIpGrantRequest) error {
	var subnets []model.Subnet
	err := tx.NewSelect().Model(&subnets).Column("id", "controller_network_segment_id", "site_id", "tenant_id", "ipv4_block_id", "ipv6_block_id", "is_missing_on_site").
		Where("(su.ipv4_block_id IN (?) OR su.ipv6_block_id IN (?))", bun.In(grantIDs), bun.In(grantIDs)).Order("su.id").Scan(ctx)
	if err != nil {
		return err
	}
	for _, subnet := range subnets {
		if subnet.IPv6BlockID != nil && grants[*subnet.IPv6BlockID] != nil {
			return fmt.Errorf("cannot export Subnet %s: Core cannot bind its IPv6 grant %s", subnet.ID, *subnet.IPv6BlockID)
		}
		id := *subnet.IPv4BlockID
		if subnet.SiteID != siteID || subnet.TenantID != *byID[id].TenantID {
			return fmt.Errorf("site or tenant mismatch between Subnet %s and grant %s", subnet.ID, id)
		}
		if subnet.IsMissingOnSite {
			return fmt.Errorf("cannot bind Subnet %s to grant %s: inventory reports it missing on Site %s", subnet.ID, id, siteID)
		}
		grants[id].ExistingSubnetIds = append(grants[id].ExistingSubnetIds, &corev1.NetworkSegmentId{Value: subnet.GetSiteID().String()})
	}
	var children []model.VpcPrefix
	err = tx.NewSelect().Model(&children).Column("id", "site_id", "tenant_id", "ip_block_id", "is_missing_on_site").
		Where("vp.ip_block_id IN (?)", bun.In(grantIDs)).Order("vp.id").Scan(ctx)
	if err != nil {
		return err
	}
	for _, child := range children {
		id := *child.IPBlockID
		if child.SiteID != siteID || child.TenantID != *byID[id].TenantID {
			return fmt.Errorf("site or tenant mismatch between VPC Prefix %s and grant %s", child.ID, id)
		}
		if child.IsMissingOnSite {
			return fmt.Errorf("cannot bind VPC Prefix %s to grant %s: inventory reports it missing on Site %s", child.ID, id, siteID)
		}
		grants[id].ExistingVpcPrefixIds = append(grants[id].ExistingVpcPrefixIds, &corev1.VpcPrefixId{Value: child.ID.String()})
	}
	return nil
}

// Core imports complete Allocations. Visit each source grant's Allocation before
// its consumer, including when one Allocation depends on several others.
func orderProviderIPAllocations(allocations []*corev1.CreateProviderIpAllocationRequest, owners map[string]*corev1.CreateProviderIpAllocationRequest) ([]*corev1.CreateProviderIpAllocationRequest, error) {
	var ordered []*corev1.CreateProviderIpAllocationRequest
	visiting := make(map[string]bool)
	done := make(map[string]bool)
	var visit func(*corev1.CreateProviderIpAllocationRequest) error
	visit = func(request *corev1.CreateProviderIpAllocationRequest) error {
		id := request.AllocationId.Value
		if done[id] {
			return nil
		}
		if visiting[id] {
			return fmt.Errorf("cyclic provider grant dependency at Allocation %s", id)
		}
		visiting[id] = true
		for _, grant := range request.Grants {
			parent := owners[grant.SourceId.Value]
			if parent != nil {
				err := visit(parent)
				if err != nil {
					return err
				}
			}
		}
		delete(visiting, id)
		done[id] = true
		ordered = append(ordered, request)
		return nil
	}
	for _, request := range allocations {
		err := visit(request)
		if err != nil {
			return nil, err
		}
	}
	return ordered, nil
}
