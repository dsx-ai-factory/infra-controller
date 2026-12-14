// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"bytes"
	"encoding/json"
	"net/netip"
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
	createBlock := func(t *testing.T, st *model.Site, tenant *uuid.UUID, managed bool, cidr string, link *uuid.UUID) *model.IPBlock {
		t.Helper()
		prefix := netip.MustParsePrefix(cidr)
		family := model.IPBlockProtocolVersionV4
		if prefix.Addr().Is6() {
			family = model.IPBlockProtocolVersionV6
		}
		block, err := model.NewIPBlockDAO(session).Create(ctx, nil, model.IPBlockCreateInput{
			Name: uuid.NewString(), SiteID: st.ID, InfrastructureProviderID: provider.ID,
			TenantID: tenant, Managed: &managed, Prefix: prefix.Addr().String(), PrefixLength: prefix.Bits(),
			RoutingType: model.IPBlockRoutingTypeDatacenterOnly, ProtocolVersion: family,
			SitePrefixID: link, Status: model.IPBlockStatusReady, CreatedBy: &user.ID,
		})
		require.NoError(t, err)
		return block
	}
	root := createBlock(t, site, nil, true, "10.2.0.0/24", &sitePrefix)
	parent := createBlock(t, site, &parentTenant.ID, true, "10.2.0.0/24", nil)
	child := createBlock(t, site, &childTenant.ID, true, "10.2.0.0/26", nil)
	createBlock(t, site, &childTenant.ID, false, "10.2.0.0/24", new(uuid.New()))
	otherRoot := createBlock(t, otherSite, nil, true, "10.2.0.0/24", nil)
	retired := createBlock(t, site, nil, true, "10.2.0.0/24", nil)
	_, err := session.DB.NewDelete().Model(retired).WherePK().Exec(ctx)
	require.NoError(t, err)
	allocate := func(t *testing.T, id string, owner *model.Tenant, source, grant *model.IPBlock) *model.AllocationConstraint {
		t.Helper()
		a := &model.Allocation{ID: uuid.MustParse(id), InfrastructureProviderID: provider.ID, TenantID: owner.ID, SiteID: source.SiteID, CreatedBy: user.ID, Status: model.AllocationStatusRegistered}
		_, err := session.DB.NewInsert().Model(a).Exec(ctx)
		require.NoError(t, err)
		constraint, err := model.NewAllocationConstraintDAO(session).Create(ctx, nil, model.AllocationConstraintCreateInput{
			AllocationID: a.ID, ResourceType: model.AllocationResourceTypeIPBlock, ResourceTypeID: source.ID,
			ConstraintType: model.AllocationConstraintTypeReserved, ConstraintValue: grant.PrefixLength, DerivedResourceID: &grant.ID, CreatedBy: user.ID,
		})
		require.NoError(t, err)
		return constraint
	}
	parentConstraint := allocate(t, "ffffffff-0000-4000-8000-000000000001", parentTenant, root, parent)
	childConstraint := allocate(t, "00000001-0000-4000-8000-000000000002", childTenant, parent, child)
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
	checkConstraintError := func(row any, assignment string, value, original any, details ...string) func(*testing.T) {
		return func(t *testing.T) {
			_, err := session.DB.NewUpdate().Model(row).Set(assignment, value).WherePK().Exec(ctx)
			require.NoError(t, err)
			t.Cleanup(func() {
				_, err := session.DB.NewUpdate().Model(row).Set(assignment, original).WherePK().Exec(ctx)
				require.NoError(t, err)
			})
			data, err := run(site.ID)
			require.ErrorContains(t, err, childConstraint.ID.String())
			for _, detail := range details {
				require.ErrorContains(t, err, detail)
			}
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
		{"deleting source requires its SitePrefix to preserve retirement", func(t *testing.T) {
			_, err := session.DB.NewUpdate().Model(root).Set("status = ?", model.IPBlockStatusDeleting).WherePK().Exec(ctx)
			require.NoError(t, err)
			t.Cleanup(func() {
				_, err := session.DB.NewUpdate().Model(root).Set("status = ?", root.Status).Set("site_prefix_id = ?", sitePrefix).WherePK().Exec(ctx)
				require.NoError(t, err)
			})
			data, err := run(site.ID)
			require.NoError(t, err)
			var export providerIPExport
			require.NoError(t, json.Unmarshal(data, &export))
			require.Len(t, export.Calls, 2)
			var source corev1.RegisterProviderIpSourceRequest
			require.NoError(t, protojson.Unmarshal(export.Calls[0].Request, &source))
			require.Equal(t, root.ID.String(), source.GetId().GetValue())
			require.Equal(t, sitePrefix.String(), source.GetSitePrefixId().GetValue())

			_, err = session.DB.NewUpdate().Model(root).Set("site_prefix_id = NULL").WherePK().Exec(ctx)
			require.NoError(t, err)
			data, err = run(site.ID)
			require.ErrorContains(t, err, root.ID.String())
			require.ErrorContains(t, err, "Deleting")
			require.ErrorContains(t, err, "SitePrefix")
			require.Empty(t, data)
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
		{"constraint missing its derived block ID", checkConstraintError(childConstraint, "derived_resource_id = ?", nil, child.ID, "derived_resource_id")},
		{"grant and Allocation disagree on the recipient tenant", checkConstraintError(child, "tenant_id = ?", parentTenant.ID, childTenant.ID, child.ID.String(), parentTenant.ID.String(), childTenant.ID.String())},
		{"grant routing type differs from its source", checkConstraintError(child, "routing_type = ?", model.IPBlockRoutingTypePublic, parent.RoutingType, child.ID.String(), model.IPBlockRoutingTypePublic, parent.RoutingType)},
		{"grant prefix length differs from its constraint", checkConstraintError(childConstraint, "constraint_value = ?", 27, child.PrefixLength, child.ID.String(), "/26", "/27")},
		{"IPv6 grants support VPC Prefixes and reject funded Subnets", func(t *testing.T) {
			st := model.TestBuildSite(t, session, provider, "ipv6", user)
			v6Root := createBlock(t, st, nil, true, "fd42::/48", nil)
			v6Grant := createBlock(t, st, &childTenant.ID, true, "fd42::/64", nil)
			allocate(t, uuid.NewString(), childTenant, v6Root, v6Grant)
			v4Root := createBlock(t, st, nil, true, "10.3.0.0/16", nil)
			v4Grant := createBlock(t, st, &childTenant.ID, true, "10.3.0.0/24", nil)
			allocate(t, uuid.NewString(), childTenant, v4Root, v4Grant)
			vpc := model.TestBuildVPC(t, session, "ipv6-vpc", provider, childTenant, st, nil, nil, nil, model.VpcStatusReady, user, nil)
			prefix, err := model.NewVpcPrefixDAO(session).Create(ctx, nil, model.VpcPrefixCreateInput{
				Name: "v6-prefix", SiteID: st.ID, TenantID: childTenant.ID, TenantOrg: childTenant.Org, VpcID: vpc.ID,
				IpBlockID: &v6Grant.ID, Prefix: "fd42::100/120", PrefixLength: 120, Status: model.VpcPrefixStatusReady, CreatedBy: user.ID,
			})
			require.NoError(t, err)
			for _, tc := range []struct {
				name     string
				v4Block  *uuid.UUID
				v4Prefix *string
				length   int
			}{
				{"IPv6 only", nil, nil, 120},
				{"IPv4 and IPv6", &v4Grant.ID, new("10.3.0.0"), 28},
			} {
				t.Run(tc.name, func(t *testing.T) {
					s, err := model.NewSubnetDAO(session).Create(ctx, nil, model.SubnetCreateInput{
						Name: "legacy", SiteID: st.ID, TenantID: childTenant.ID, Org: childTenant.Org, VpcID: vpc.ID,
						IPv4BlockID: tc.v4Block, IPv4Prefix: tc.v4Prefix, IPv6BlockID: &v6Grant.ID, IPv6Prefix: new("fd42::"),
						PrefixLength: tc.length, Status: model.SubnetStatusReady, CreatedBy: user.ID,
					})
					require.NoError(t, err)
					t.Cleanup(func() {
						_, err := session.DB.NewDelete().Model(s).WherePK().Exec(ctx)
						require.NoError(t, err)
					})
					data, err := run(st.ID)
					require.ErrorContains(t, err, "IPv6")
					require.ErrorContains(t, err, s.ID.String())
					require.ErrorContains(t, err, v6Grant.ID.String())
					require.Empty(t, data)
				})
			}
			data, err := run(st.ID)
			require.NoError(t, err)
			var export providerIPExport
			require.NoError(t, json.Unmarshal(data, &export))
			require.Len(t, export.Calls, 3)
			var imported corev1.ImportProviderIpAllocationsRequest
			require.NoError(t, protojson.Unmarshal(export.Calls[2].Request, &imported))
			var bound []string
			for _, a := range imported.Allocations {
				for _, g := range a.Grants {
					if g.GetId().GetValue() == v6Grant.ID.String() {
						require.Equal(t, "fd42::/64", g.GetSelection().GetExactPrefix())
						for _, id := range g.ExistingVpcPrefixIds {
							bound = append(bound, id.Value)
						}
					}
				}
			}
			require.Equal(t, []string{prefix.ID.String()}, bound)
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
