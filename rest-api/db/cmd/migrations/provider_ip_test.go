// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"bytes"
	"encoding/json"
	"testing"

	"github.com/google/uuid"
	"github.com/stretchr/testify/require"
	"github.com/urfave/cli/v2"
	"google.golang.org/protobuf/encoding/protojson"

	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/util"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

func TestProviderIPExportCommand(t *testing.T) {
	ctx := t.Context()
	session := util.TestInitDB(t)
	t.Cleanup(session.Close)
	model.TestSetupSchema(t, session)
	user := model.TestBuildUser(t, session, "export", "provider", nil)
	provider := model.TestBuildInfrastructureProvider(t, session, "provider", "provider", user)
	site := model.TestBuildSite(t, session, provider, "site", user)
	otherSite := model.TestBuildSite(t, session, provider, "other-site", user)
	parentTenant := model.TestBuildTenant(t, session, "A", "org-a", user)
	childTenant := model.TestBuildTenant(t, session, "B", "org-b", user)
	sitePrefix := uuid.New()
	createBlock := func(st *model.Site, tenant *uuid.UUID, managed bool, length int, link *uuid.UUID) *model.IPBlock {
		block, err := model.NewIPBlockDAO(session).Create(ctx, nil, model.IPBlockCreateInput{
			Name: uuid.NewString(), SiteID: st.ID, InfrastructureProviderID: provider.ID,
			TenantID: tenant, Managed: &managed, Prefix: "10.2.0.0", PrefixLength: length,
			RoutingType: model.IPBlockRoutingTypeDatacenterOnly, ProtocolVersion: model.IPBlockProtocolVersionV4,
			SitePrefixID: link, Status: model.IPBlockStatusReady, CreatedBy: &user.ID,
		})
		require.NoError(t, err)
		return block
	}
	root := createBlock(site, nil, true, 24, &sitePrefix)
	parent := createBlock(site, &parentTenant.ID, true, 24, nil)
	child := createBlock(site, &childTenant.ID, true, 26, nil)
	createBlock(site, &childTenant.ID, false, 24, new(uuid.New()))
	otherRoot := createBlock(otherSite, nil, true, 24, nil)
	retired := createBlock(site, nil, true, 24, nil)
	_, err := session.DB.NewDelete().Model(retired).WherePK().Exec(ctx)
	require.NoError(t, err)
	allocate := func(id string, owner *model.Tenant, source, grant *model.IPBlock) *model.AllocationConstraint {
		a := &model.Allocation{ID: uuid.MustParse(id), InfrastructureProviderID: provider.ID, TenantID: owner.ID, SiteID: site.ID, CreatedBy: user.ID, Status: model.AllocationStatusRegistered}
		_, err := session.DB.NewInsert().Model(a).Exec(ctx)
		require.NoError(t, err)
		constraint, err := model.NewAllocationConstraintDAO(session).Create(ctx, nil, model.AllocationConstraintCreateInput{
			AllocationID: a.ID, ResourceType: model.AllocationResourceTypeIPBlock, ResourceTypeID: source.ID,
			ConstraintType: model.AllocationConstraintTypeReserved, ConstraintValue: grant.PrefixLength, DerivedResourceID: &grant.ID, CreatedBy: user.ID,
		})
		require.NoError(t, err)
		return constraint
	}
	parentConstraint := allocate("ffffffff-0000-4000-8000-000000000001", parentTenant, root, parent)
	childConstraint := allocate("00000001-0000-4000-8000-000000000002", childTenant, parent, child)
	_, err = model.NewAllocationConstraintDAO(session).Create(ctx, nil, model.AllocationConstraintCreateInput{
		AllocationID: childConstraint.AllocationID, ResourceType: model.AllocationResourceTypeInstanceType, ResourceTypeID: uuid.New(),
		ConstraintType: model.AllocationConstraintTypeReserved, ConstraintValue: 2, CreatedBy: user.ID,
	})
	require.NoError(t, err)
	vpc := model.TestBuildVPC(t, session, "vpc", provider, childTenant, site, nil, nil, nil, model.VpcStatusReady, user, nil)
	segmentID := uuid.New()
	subnet, err := model.NewSubnetDAO(session).Create(ctx, nil, model.SubnetCreateInput{
		Name: "subnet", SiteID: site.ID, TenantID: childTenant.ID, Org: childTenant.Org, VpcID: vpc.ID,
		IPv4BlockID: &child.ID, IPv4Prefix: new("10.2.0.0"), PrefixLength: 28, ControllerNetworkSegmentID: &segmentID,
		Status: model.SubnetStatusReady, CreatedBy: user.ID,
	})
	require.NoError(t, err)
	prefix, err := model.NewVpcPrefixDAO(session).Create(ctx, nil, model.VpcPrefixCreateInput{
		Name: "prefix", SiteID: site.ID, TenantID: childTenant.ID, TenantOrg: childTenant.Org, VpcID: vpc.ID,
		IpBlockID: &child.ID, Prefix: "10.2.0.32/27", PrefixLength: 27, Status: model.VpcPrefixStatusReady, CreatedBy: user.ID,
	})
	require.NoError(t, err)
	run := func(id uuid.UUID) ([]byte, error) {
		var out bytes.Buffer
		app := &cli.App{Writer: &out, Commands: []*cli.Command{newDBCommand(nil, session)}}
		err := app.RunContext(ctx, []string{"nico", "db", "export-provider-ip-allocations", "--site", id.String()})
		return out.Bytes(), err
	}
	checkMissingChild := func(row any, id uuid.UUID) func(*testing.T) {
		return func(t *testing.T) {
			_, err := session.DB.NewUpdate().Model(row).Set("is_missing_on_site = TRUE").WherePK().Exec(ctx)
			require.NoError(t, err)
			t.Cleanup(func() {
				_, err := session.DB.NewUpdate().Model(row).Set("is_missing_on_site = FALSE").WherePK().Exec(ctx)
				require.NoError(t, err)
			})
			data, err := run(site.ID)
			require.ErrorContains(t, err, id.String())
			require.ErrorContains(t, err, "missing on Site")
			require.Empty(t, data)
		}
	}
	cases := []struct {
		name  string
		check func(*testing.T)
	}{
		{"exports only provider lineage in dependency order with Site child IDs", func(t *testing.T) {
			data, err := run(site.ID)
			require.NoError(t, err)
			var export providerIPExport
			require.NoError(t, json.Unmarshal(data, &export))
			require.Equal(t, site.ID, export.SiteID)
			require.Len(t, export.Calls, 2)
			require.Equal(t, corev1.Forge_RegisterProviderIpSource_FullMethodName, export.Calls[0].Method)
			var source corev1.RegisterProviderIpSourceRequest
			require.NoError(t, protojson.Unmarshal(export.Calls[0].Request, &source))
			require.Equal(t, root.ID.String(), source.GetId().GetValue())
			require.Equal(t, sitePrefix.String(), source.GetSitePrefixId().GetValue())
			require.Equal(t, "10.2.0.0/24", source.Prefix)
			require.Equal(t, corev1.Forge_ImportProviderIpAllocations_FullMethodName, export.Calls[1].Method)
			var req corev1.ImportProviderIpAllocationsRequest
			require.NoError(t, protojson.Unmarshal(export.Calls[1].Request, &req))
			require.Len(t, req.Allocations, 2)
			for i, c := range []*model.AllocationConstraint{parentConstraint, childConstraint} {
				a := req.Allocations[i]
				require.Equal(t, c.AllocationID.String(), a.GetAllocationId().GetValue())
				require.Len(t, a.Grants, 1)
				require.Equal(t, c.DerivedResourceID.String(), a.Grants[0].GetId().GetValue())
				require.Equal(t, c.ID.String(), a.Grants[0].GetConstraintId().GetValue())
				require.Equal(t, c.ResourceTypeID.String(), a.Grants[0].GetSourceId().GetValue())
			}
			require.Equal(t, parentTenant.Org, req.Allocations[0].TenantOrganizationId)
			require.Equal(t, source.Prefix, req.Allocations[0].Grants[0].GetSelection().GetExactPrefix())
			require.Equal(t, childTenant.Org, req.Allocations[1].TenantOrganizationId)
			g := req.Allocations[1].Grants[0]
			require.Equal(t, "10.2.0.0/26", g.GetSelection().GetExactPrefix())
			require.Len(t, g.ExistingSubnetIds, 1)
			require.Equal(t, segmentID.String(), g.ExistingSubnetIds[0].Value)
			require.Len(t, g.ExistingVpcPrefixIds, 1)
			require.Equal(t, prefix.ID.String(), g.ExistingVpcPrefixIds[0].Value)
		}},
		{"Subnet missing on Site reports its REST ID", checkMissingChild(subnet, subnet.ID)},
		{"VPC Prefix missing on Site reports its REST ID", checkMissingChild(prefix, prefix.ID)},
		{"source-only Site omits empty import", func(t *testing.T) {
			data, err := run(otherSite.ID)
			require.NoError(t, err)
			var export providerIPExport
			require.NoError(t, json.Unmarshal(data, &export))
			require.Len(t, export.Calls, 1)
			require.Equal(t, corev1.Forge_RegisterProviderIpSource_FullMethodName, export.Calls[0].Method)
		}},
		{"invalid source CIDR cannot silently change the network on import", func(t *testing.T) {
			_, err := session.DB.NewUpdate().Model(otherRoot).Set("prefix = ?", "10.2.0.1").WherePK().Exec(ctx)
			require.NoError(t, err)
			t.Cleanup(func() {
				_, err := session.DB.NewUpdate().Model(otherRoot).Set("prefix = ?", otherRoot.Prefix).WherePK().Exec(ctx)
				require.NoError(t, err)
			})
			data, err := run(otherSite.ID)
			require.ErrorContains(t, err, otherRoot.ID.String())
			require.Empty(t, data)
		}},
		{"grant and Allocation disagree on the recipient tenant", func(t *testing.T) {
			_, err := session.DB.NewUpdate().Model(child).Set("tenant_id = ?", parentTenant.ID).WherePK().Exec(ctx)
			require.NoError(t, err)
			t.Cleanup(func() {
				_, err := session.DB.NewUpdate().Model(child).Set("tenant_id = ?", childTenant.ID).WherePK().Exec(ctx)
				require.NoError(t, err)
			})
			data, err := run(site.ID)
			require.ErrorContains(t, err, childConstraint.ID.String())
			require.ErrorContains(t, err, child.ID.String())
			require.Empty(t, data)
		}},
		{"incomplete Allocation fails without printing partial registration calls", func(t *testing.T) {
			_, err := session.DB.NewDelete().Model(childConstraint).WherePK().Exec(ctx)
			require.NoError(t, err)
			t.Cleanup(func() {
				_, err := session.DB.NewUpdate().Model(childConstraint).Set("deleted = NULL").WherePK().WhereDeleted().Exec(ctx)
				require.NoError(t, err)
			})
			data, err := run(site.ID)
			require.ErrorContains(t, err, child.ID.String())
			require.Empty(t, data)
		}},
	}
	for _, tc := range cases {
		t.Run(tc.name, tc.check)
	}
}
