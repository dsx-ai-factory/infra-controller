// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"slices"
	"strings"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"gopkg.in/yaml.v3"

	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	"github.com/NVIDIA/infra-controller/rest-api/openapi"
)

// queryContract lists what a GET handler validates for its query parameters.
type queryContract struct {
	// relations are the accepted includeRelation values
	relations []string
	// statuses are the accepted status values
	statuses []string
	// orderBy are the fields accepted by pageRequest.Validate
	orderBy []string
	// params are other query parameters the handler reads
	params []string
}

func keys[K ~string, V any](m map[K]V) []string {
	out := make([]string, 0, len(m))
	for k := range m {
		out = append(out, string(k))
	}
	slices.Sort(out)
	return out
}

// TestQueryParameterContract checks that the OpenAPI query parameters of each GET
// operation match what its handler validates, so nicocli flags and help stay in
// sync with the API.
func TestQueryParameterContract(t *testing.T) {
	var spec map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &spec))

	contracts := map[string]queryContract{
		"get-all-allocation":                      {relations: keys(cdbm.AllocationRelatedEntities), statuses: keys(cdbm.AllocationStatusMap), orderBy: cdbm.AllocationOrderByFields, params: []string{"constraintType", "constraintValue", "id", "resourceType", "resourceTypeId", "siteId", "status", "tenantId"}},
		"get-all-audit-entry":                     {orderBy: cdbm.AuditEntryOrderByFields, params: []string{"failedOnly"}},
		"get-all-derived-ipblock":                 {relations: keys(cdbm.IPBlockRelatedEntities), statuses: keys(cdbm.IPBlockStatusMap), orderBy: cdbm.IPBlockOrderByFields, params: []string{"status"}},
		"get-all-dhcp-option-set":                 {relations: keys(cdbm.DhcpOptionSetRelatedEntities), statuses: keys(cdbm.DhcpOptionSetStatusMap), orderBy: cdbm.DhcpOptionSetOrderByFields},
		"get-all-dpu-extension-service":           {relations: keys(cdbm.DpuExtensionServiceRelatedEntities), statuses: keys(cdbm.DpuExtensionServiceStatusMap), orderBy: cdbm.DpuExtensionServiceOrderByFields, params: []string{"siteId", "status"}},
		"get-all-expected-machine":                {relations: keys(cdbm.ExpectedMachineRelatedEntities), orderBy: cdbm.ExpectedMachineOrderByFields, params: []string{"siteId"}},
		"get-all-expected-power-shelf":            {relations: keys(cdbm.ExpectedPowerShelfRelatedEntities), orderBy: cdbm.ExpectedPowerShelfOrderByFields, params: []string{"siteId"}},
		"get-all-expected-rack":                   {relations: keys(cdbm.ExpectedRackRelatedEntities), orderBy: cdbm.ExpectedRackOrderByFields, params: []string{"siteId"}},
		"get-all-expected-rack-group":             {relations: keys(cdbm.ExpectedRackGroupRelatedEntities), orderBy: cdbm.ExpectedRackGroupOrderByFields, params: []string{"siteId"}},
		"get-all-expected-switch":                 {relations: keys(cdbm.ExpectedSwitchRelatedEntities), orderBy: cdbm.ExpectedSwitchOrderByFields, params: []string{"siteId"}},
		"get-all-infiniband-interface":            {relations: keys(cdbm.InfiniBandInterfaceRelatedEntities), statuses: keys(cdbm.InfiniBandInterfaceStatusMap), orderBy: cdbm.InfiniBandInterfaceOrderByFields, params: []string{"infinibandPartitionId", "instanceId", "siteId", "status"}},
		"get-all-infiniband-partition":            {relations: keys(cdbm.InfiniBandPartitionRelatedEntities), statuses: keys(cdbm.InfiniBandPartitionStatusMap), orderBy: cdbm.InfiniBandPartitionOrderByFields, params: []string{"siteId", "status"}},
		"get-all-instance":                        {relations: keys(cdbm.InstanceRelatedEntities), statuses: keys(cdbm.InstanceStatusMap), orderBy: cdbm.InstanceOrderByFields, params: []string{"infrastructureProviderId", "instanceTypeId", "ipAddress", "machineId", "name", "networkSecurityGroupId", "operatingSystemId", "siteId", "status", "vpcId"}},
		"get-all-instance-infiniband-interface":   {relations: keys(cdbm.InfiniBandInterfaceRelatedEntities), statuses: keys(cdbm.InfiniBandInterfaceStatusMap), orderBy: cdbm.InfiniBandInterfaceOrderByFields},
		"get-all-instance-nvlink-interface":       {relations: keys(cdbm.NVLinkInterfaceRelatedEntities), statuses: keys(cdbm.NVLinkInterfaceStatusMap), orderBy: cdbm.NVLinkInterfaceOrderByFields},
		"get-all-instance-type":                   {relations: keys(cdbm.InstanceTypeRelatedEntities), statuses: keys(cdbm.InstanceTypeStatusMap), orderBy: cdbm.InstanceTypeOrderByFields, params: []string{"excludeUnallocated", "includeAllocationStats", "includeMachineAssignment", "siteId", "status"}},
		"get-all-interface":                       {relations: keys(cdbm.InterfaceRelatedEntities), statuses: keys(cdbm.InterfaceStatusMap), orderBy: cdbm.InterfaceOrderByFields},
		"get-all-interfaces":                      {relations: keys(cdbm.InterfaceRelatedEntities), statuses: keys(cdbm.InterfaceStatusMap), orderBy: cdbm.InterfaceOrderByFields},
		"get-all-ipblock":                         {relations: keys(cdbm.IPBlockRelatedEntities), statuses: keys(cdbm.IPBlockStatusMap), orderBy: cdbm.IPBlockOrderByFields, params: []string{"includeUsageStats", "siteId", "status"}},
		"get-all-ipxe-template":                   {orderBy: cdbm.IpxeTemplateOrderByFields, params: []string{"siteId"}},
		"get-all-machine":                         {relations: keys(cdbm.MachineRelatedEntities), statuses: keys(cdbm.MachineStatusMap), orderBy: cdbm.MachineOrderByFields, params: []string{"capabilityName", "capabilityType", "hasInstance", "hasInstanceType", "hwSkuDeviceType", "id", "includeMetadata", "instanceTypeId", "isMissingOnSite", "siteId", "status", "tenantId"}},
		"get-all-machine-capabilities":            {orderBy: cdbm.MachineCapabilityDistinctOrderByFields, params: []string{"capacity", "count", "deviceType", "frequency", "hasInstanceType", "inactiveDevices", "name", "siteId", "type", "vendor"}},
		"get-all-network-security-group":          {relations: keys(cdbm.NetworkSecurityGroupRelatedEntities), statuses: keys(cdbm.NetworkSecurityGroupStatusMap), orderBy: cdbm.NetworkSecurityGroupOrderByFields, params: []string{"includeAttachmentStats", "siteId", "status"}},
		"get-all-nvlink-interface":                {relations: keys(cdbm.NVLinkInterfaceRelatedEntities), statuses: keys(cdbm.NVLinkInterfaceStatusMap), orderBy: cdbm.NVLinkInterfaceOrderByFields, params: []string{"instanceId", "nvLinkDomainId", "nvLinkLogicalPartitionId", "siteId", "status"}},
		"get-all-nvlink-logical-partition":        {relations: keys(cdbm.NVLinkLogicalPartitionRelatedEntities), statuses: keys(cdbm.NVLinkLogicalPartitionStatusMap), orderBy: cdbm.NVLinkLogicalPartitionOrderByFields, params: []string{"includeInterfaces", "includeStats", "includeVpcs", "siteId", "status"}},
		"get-all-operating-system":                {relations: keys(cdbm.OperatingSystemRelatedEntities), statuses: keys(cdbm.OperatingSystemStatusMap), orderBy: cdbm.OperatingSystemOrderByFields, params: []string{"siteId", "status", "type"}},
		"get-all-site":                            {relations: keys(cdbm.SiteRelatedEntities), statuses: keys(cdbm.SiteStatusMap), orderBy: cdbm.SiteOrderByFields, params: []string{"status"}},
		"get-all-sku":                             {orderBy: cdbm.SkuOrderByFields, params: []string{"siteId"}},
		"get-all-spectrumx-partition":             {relations: keys(cdbm.SpectrumXPartitionRelatedEntities), statuses: keys(cdbm.SpectrumXPartitionStatusMap), orderBy: cdbm.SpectrumXPartitionOrderByFields, params: []string{"siteId", "status"}},
		"get-all-ssh-key":                         {relations: keys(cdbm.SSHKeyRelatedEntities), orderBy: cdbm.SSHKeyOrderByFields, params: []string{"sshKeyGroupId"}},
		"get-all-ssh-key-group":                   {relations: keys(cdbm.SSHKeyGroupRelatedEntities), orderBy: cdbm.SSHKeyGroupOrderByFields, params: []string{"instanceId", "siteId", "status"}},
		"get-all-subnet":                          {relations: keys(cdbm.SubnetRelatedEntities), statuses: keys(cdbm.SubnetStatusMap), orderBy: cdbm.SubnetOrderByFields, params: []string{"includeUsageStats", "siteId", "status", "vpcId"}},
		"get-all-tenant-account":                  {relations: keys(cdbm.TenantAccountRelatedEntities), statuses: keys(cdbm.TenantAccountStatusMap), orderBy: cdbm.TenantAccountOrderByFields, params: []string{"status", "tenantId"}},
		"get-all-vpc":                             {relations: keys(cdbm.VpcRelatedEntities), statuses: keys(cdbm.VpcStatusMap), orderBy: cdbm.VpcOrderByFields, params: []string{"networkSecurityGroupId", "nvLinkLogicalPartitionId", "siteId", "status"}},
		"get-all-vpc-peering":                     {relations: keys(cdbm.VpcPeeringRelatedEntities), statuses: keys(cdbm.VpcPeeringStatusMap), orderBy: cdbm.VpcPeeringOrderByFields, params: []string{"isMultiTenant", "peerTenantId", "siteId", "status", "vpcId"}},
		"get-all-vpc-prefix":                      {relations: keys(cdbm.VpcPrefixRelatedEntities), statuses: keys(cdbm.VpcPrefixStatusMap), orderBy: cdbm.VpcPrefixOrderByFields, params: []string{"includeUsageStats", "siteId", "status", "vpcId"}},
		"get-allocation":                          {relations: keys(cdbm.AllocationRelatedEntities)},
		"get-credential-rotation-status":          {params: []string{"credentialType", "deviceMac", "siteId"}},
		"get-current-tenant-routing-profile":      {params: []string{"siteId"}},
		"get-dhcp-option-set":                     {relations: keys(cdbm.DhcpOptionSetRelatedEntities)},
		"get-dpu-extension-service":               {relations: keys(cdbm.DpuExtensionServiceRelatedEntities)},
		"get-expected-machine":                    {relations: keys(cdbm.ExpectedMachineRelatedEntities)},
		"get-expected-power-shelf":                {relations: keys(cdbm.ExpectedPowerShelfRelatedEntities)},
		"get-expected-rack":                       {relations: keys(cdbm.ExpectedRackRelatedEntities)},
		"get-expected-rack-group":                 {relations: keys(cdbm.ExpectedRackGroupRelatedEntities)},
		"get-expected-switch":                     {relations: keys(cdbm.ExpectedSwitchRelatedEntities)},
		"get-infiniband-partition":                {relations: keys(cdbm.InfiniBandPartitionRelatedEntities)},
		"get-instance":                            {relations: keys(cdbm.InstanceRelatedEntities)},
		"get-instance-status-history":             {orderBy: cdbm.StatusDetailOrderByFields},
		"get-instance-type":                       {relations: keys(cdbm.InstanceTypeRelatedEntities), params: []string{"includeAllocationStats", "includeMachineAssignment"}},
		"get-instance-type-machine-association":   {orderBy: cdbm.MachineInstanceTypeOrderByFields},
		"get-ipblock":                             {relations: keys(cdbm.IPBlockRelatedEntities), params: []string{"includeUsageStats"}},
		"get-machine":                             {relations: keys(cdbm.MachineRelatedEntities), params: []string{"includeMetadata"}},
		"get-machine-gpu-stats":                   {params: []string{"siteId"}},
		"get-machine-instance-type-stats":         {params: []string{"siteId"}},
		"get-machine-instance-type-stats-summary": {params: []string{"siteId"}},
		"get-machine-status-history":              {orderBy: cdbm.StatusDetailOrderByFields},
		"get-network-security-group":              {relations: keys(cdbm.NetworkSecurityGroupRelatedEntities), params: []string{"includeAttachmentStats"}},
		"get-nvlink-logical-partition":            {relations: keys(cdbm.NVLinkLogicalPartitionRelatedEntities), params: []string{"includeInterfaces", "includeStats", "includeVpcs"}},
		"get-operating-system":                    {relations: keys(cdbm.OperatingSystemRelatedEntities)},
		"get-rack-power-state":                    {params: []string{"siteId"}},
		"get-site":                                {relations: keys(cdbm.SiteRelatedEntities)},
		"get-site-status-history":                 {orderBy: cdbm.StatusDetailOrderByFields},
		"get-spectrumx-partition":                 {relations: keys(cdbm.SpectrumXPartitionRelatedEntities)},
		"get-ssh-key":                             {relations: keys(cdbm.SSHKeyRelatedEntities)},
		"get-ssh-key-group":                       {relations: keys(cdbm.SSHKeyGroupRelatedEntities)},
		"get-subnet":                              {relations: keys(cdbm.SubnetRelatedEntities), params: []string{"includeUsageStats"}},
		"get-tenant-account":                      {relations: keys(cdbm.TenantAccountRelatedEntities)},
		"get-tenant-instance-type-stats":          {params: []string{"siteId"}},
		"get-tray":                                {params: []string{"siteId"}},
		"get-tray-power-state":                    {params: []string{"siteId"}},
		"get-vpc":                                 {relations: keys(cdbm.VpcRelatedEntities)},
		"get-vpc-peering":                         {relations: keys(cdbm.VpcPeeringRelatedEntities)},
		"get-vpc-prefix":                          {relations: keys(cdbm.VpcPrefixRelatedEntities), params: []string{"includeUsageStats"}},
		"validate-rack":                           {params: []string{"siteId"}},
		"validate-tray":                           {params: []string{"siteId"}},
	}

	// Values the handler accepts that the spec leaves out on purpose, by
	// operation ID and query parameter.
	undocumented := map[string]map[string][]string{
		// TenantContact is always included in the response.
		"get-all-tenant-account": {"includeRelation": {cdbm.TenantContactRelationName}},
		"get-tenant-account":     {"includeRelation": {cdbm.TenantContactRelationName}},
		// APIVpcPeering has no infrastructureProvider field.
		"get-all-vpc-peering": {"includeRelation": {cdbm.InfrastructureProviderRelationName}},
		"get-vpc-peering":     {"includeRelation": {cdbm.InfrastructureProviderRelationName}},
		// The InfiniBand and NVLink interface responses have no site field.
		"get-all-infiniband-interface":          {"includeRelation": {cdbm.SiteRelationName}},
		"get-all-instance-infiniband-interface": {"includeRelation": {cdbm.SiteRelationName}},
		"get-all-nvlink-interface":              {"includeRelation": {cdbm.SiteRelationName}},
		"get-all-instance-nvlink-interface":     {"includeRelation": {cdbm.SiteRelationName}},
		// BootCompleted is a power status that never becomes the aggregated Instance status.
		// Ordering by Network Security Group name predates this check and is not documented.
		"get-all-instance": {
			"status":  {cdbm.InstancePowerStatusBootCompleted},
			"orderBy": {"NETWORK_SECURITY_GROUP.NAME_ASC", "NETWORK_SECURITY_GROUP.NAME_DESC"},
		},
	}

	operations := specGetOperations(t, spec)
	for operationID, contract := range contracts {
		t.Run(operationID, func(t *testing.T) {
			params, ok := operations[operationID]
			require.True(t, ok, "missing GET operation")

			expect := func(name string, accepted []string) {
				if len(accepted) == 0 {
					return
				}
				param, ok := params[name]
				if !assert.True(t, ok, "missing query parameter %q", name) {
					return
				}
				want := slices.DeleteFunc(slices.Compact(slices.Sorted(slices.Values(accepted))), func(v string) bool {
					return slices.Contains(undocumented[operationID][name], v)
				})
				assert.ElementsMatch(t, want, specEnum(t, spec, param), "enum of query parameter %q", name)
			}

			expect("includeRelation", contract.relations)
			expect("status", contract.statuses)
			orderBy := make([]string, 0, 2*len(contract.orderBy))
			for _, field := range contract.orderBy {
				prefix := strings.ToUpper(field) + "_"
				orderBy = append(orderBy, prefix+paginator.OrderAscending, prefix+paginator.OrderDescending)
			}
			expect("orderBy", orderBy)
			for _, name := range contract.params {
				assert.Contains(t, params, name, "missing query parameter")
			}
		})
	}
}

// specGetOperations returns the query parameters of each GET operation by operation ID.
func specGetOperations(t *testing.T, spec map[string]any) map[string]map[string]map[string]any {
	t.Helper()
	out := map[string]map[string]map[string]any{}
	paths, _ := spec["paths"].(map[string]any)
	for _, item := range paths {
		pathItem, _ := item.(map[string]any)
		get, _ := pathItem["get"].(map[string]any)
		if get == nil {
			continue
		}
		params := map[string]map[string]any{}
		for _, list := range []any{pathItem["parameters"], get["parameters"]} {
			entries, _ := list.([]any)
			for _, entry := range entries {
				param := specResolve(t, spec, entry)
				if param["in"] == "query" {
					params[param["name"].(string)] = param
				}
			}
		}
		operationID, _ := get["operationId"].(string)
		out[operationID] = params
	}
	return out
}

// specEnum returns the enum of a query parameter, looking inside arrays.
func specEnum(t *testing.T, spec map[string]any, param map[string]any) []string {
	t.Helper()
	schema := specResolve(t, spec, param["schema"])
	if schema["type"] == "array" {
		schema = specResolve(t, spec, schema["items"])
	}
	values, _ := schema["enum"].([]any)
	out := make([]string, 0, len(values))
	for _, v := range values {
		out = append(out, v.(string))
	}
	return out
}

// specResolve follows a local $ref.
func specResolve(t *testing.T, spec map[string]any, node any) map[string]any {
	t.Helper()
	m, _ := node.(map[string]any)
	ref, ok := m["$ref"].(string)
	if !ok {
		return m
	}
	var cur any = spec
	for _, part := range strings.Split(strings.TrimPrefix(ref, "#/"), "/") {
		next, ok := cur.(map[string]any)
		require.True(t, ok, "bad $ref %s", ref)
		cur = next[part]
	}
	return specResolve(t, spec, cur)
}
