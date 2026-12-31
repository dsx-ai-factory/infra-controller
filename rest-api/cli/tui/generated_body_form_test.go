// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package tui

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"

	appcli "github.com/NVIDIA/infra-controller/rest-api/cli/pkg"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

type queuedGeneratedBodyPrompter struct {
	choices        []string
	confirms       []bool
	texts          []string
	secrets        []string
	choiceOptions  [][]string
	choiceDefaults []string
}

func (p *queuedGeneratedBodyPrompter) Text(_ string, _ bool) (string, error) {
	if len(p.texts) == 0 {
		return "", fmt.Errorf("unexpected text prompt")
	}
	value := p.texts[0]
	p.texts = p.texts[1:]
	return value, nil
}

func (p *queuedGeneratedBodyPrompter) Secret(_ string, _ bool) (string, error) {
	if len(p.secrets) == 0 {
		return "", fmt.Errorf("unexpected secret prompt")
	}
	value := p.secrets[0]
	p.secrets = p.secrets[1:]
	return value, nil
}

func (p *queuedGeneratedBodyPrompter) Confirm(_ string) (bool, error) {
	if len(p.confirms) == 0 {
		return false, fmt.Errorf("unexpected confirmation prompt")
	}
	value := p.confirms[0]
	p.confirms = p.confirms[1:]
	return value, nil
}

func (p *queuedGeneratedBodyPrompter) Choice(
	_ string,
	options []string,
	defaultValue string,
) (string, error) {
	p.choiceOptions = append(p.choiceOptions, append([]string(nil), options...))
	p.choiceDefaults = append(p.choiceDefaults, defaultValue)
	if len(p.choices) == 0 {
		return "", fmt.Errorf("unexpected choice prompt")
	}
	value := p.choices[0]
	p.choices = p.choices[1:]
	return value, nil
}

func TestAddGeneratedBodyFormWithPrompter(t *testing.T) {
	for _, test := range []struct {
		name string
		run  func(*testing.T)
	}{
		{name: "resources scope and enums", run: testGeneratedBodyFormResolvesResourcesScopeAndEnums},
		{name: "optional fields", run: testGeneratedBodyFormDoesNotForceOptionalFields},
		{name: "root arrays", run: testGeneratedBodyFormGuidesRootArrayItems},
		{name: "prompted JSON", run: testGeneratedBodyFormKeepsWholeJSONEscapeHatch},
		{name: "required body modes", run: testGeneratedBodyFormRequiredBodyDoesNotOfferNone},
		{name: "supplied body", run: testGeneratedBodyFormPreservesSuppliedBody},
		{name: "firmware guided credentials", run: testGeneratedBodyFormFirmwareGuidedCredentials},
	} {
		t.Run(test.name, test.run)
	}
}

func TestBuildGeneratedBodyFormObject(t *testing.T) {
	for _, test := range []struct {
		name string
		run  func(*testing.T)
	}{
		{name: "Site before VPC selectors", run: testGeneratedBodyFormRealSchemaPersistsSiteBeforeVPCSelectors},
		{name: "nested tray Site selection", run: testGeneratedBodyFormRealSchemaUnscopedTrayFlowUsesSelectedSite},
		{name: "SKU fetch failure restores scope", run: testBuildGeneratedBodyFormObjectRestoresScopeAfterSKUFailure},
		{name: "sensitive nested arrays and JSON", run: testGeneratedBodyFormSensitiveNestedArrays},
	} {
		t.Run(test.name, test.run)
	}
}

func testGeneratedBodyFormResolvesResourcesScopeAndEnums(t *testing.T) {
	t.Helper()
	resolver := NewResolver(NewCache())
	resolver.RegisterFetcher("instance-type", func(context.Context) ([]NamedItem, error) {
		return []NamedItem{{Name: "gpu-large", ID: "instance-type-1"}}, nil
	})
	resolver.RegisterFetcher("machine", func(context.Context) ([]NamedItem, error) {
		return []NamedItem{{Name: "host-one", ID: "machine-1"}}, nil
	})
	session := &Session{
		Scope:    Scope{SiteID: "site-1"},
		Resolver: resolver,
	}
	info := appcli.GeneratedCommandInfo{
		Name:           "example create",
		HasRequestBody: true,
		BodyRootType:   "object",
		BodyFormFields: []appcli.GeneratedCommandBodyFormField{
			{JSONName: "siteId", Required: true, Type: "string"},
			{JSONName: "instanceTypeId", Required: true, Type: "string"},
			{JSONName: "machineIds", Required: true, Type: "array", ItemType: "string"},
			{JSONName: "mode", Required: true, Type: "string", Enum: []string{"Fast", "Safe"}},
			{JSONName: "enabled", Type: "boolean"},
		},
	}
	prompter := &queuedGeneratedBodyPrompter{
		choices:  []string{"guided", "Fast"},
		confirms: []bool{false},
	}

	args, err := addGeneratedBodyFormWithPrompter(session, info, nil, nil, prompter)
	require.NoError(t, err)
	require.Len(t, args, 2)
	assert.Equal(t, "--data", args[0])
	var body map[string]interface{}
	require.NoError(t, json.Unmarshal([]byte(args[1]), &body))
	assert.Equal(t, map[string]interface{}{
		"instanceTypeId": "instance-type-1",
		"machineIds":     []interface{}{"machine-1"},
		"mode":           "Fast",
		"siteId":         "site-1",
	}, body)
}

func testGeneratedBodyFormDoesNotForceOptionalFields(t *testing.T) {
	t.Helper()
	fetches := 0
	resolver := NewResolver(NewCache())
	resolver.RegisterFetcher("rack", func(context.Context) ([]NamedItem, error) {
		fetches++
		return []NamedItem{{Name: "rack-one", ID: "rack-1"}}, nil
	})
	info := appcli.GeneratedCommandInfo{
		Name:           "example update",
		HasRequestBody: true,
		BodyRootType:   "object",
		BodyFormFields: []appcli.GeneratedCommandBodyFormField{
			{JSONName: "rackId", Type: "string"},
			{JSONName: "description", Type: "string"},
		},
	}
	prompter := &queuedGeneratedBodyPrompter{
		choices:  []string{"guided"},
		confirms: []bool{false},
		texts:    []string{""},
	}

	args, err := addGeneratedBodyFormWithPrompter(
		&Session{Resolver: resolver},
		info,
		nil,
		nil,
		prompter,
	)
	require.NoError(t, err)
	assert.Empty(t, args)
	assert.Zero(t, fetches)
}

func testGeneratedBodyFormGuidesRootArrayItems(t *testing.T) {
	t.Helper()
	resolver := NewResolver(NewCache())
	resolver.RegisterFetcher("sku", func(context.Context) ([]NamedItem, error) {
		return []NamedItem{{Name: "compute-sku", ID: "sku-1"}}, nil
	})
	info := appcli.GeneratedCommandInfo{
		Name:           "expected-machine batch-create",
		HasRequestBody: true,
		BodyRootType:   "array",
		BodyFormFields: []appcli.GeneratedCommandBodyFormField{
			{JSONName: "siteId", Required: true, Type: "string"},
			{JSONName: "skuId", Type: "string"},
		},
	}
	prompter := &queuedGeneratedBodyPrompter{
		choices:  []string{"guided"},
		confirms: []bool{true, false},
	}

	args, err := addGeneratedBodyFormWithPrompter(
		&Session{Scope: Scope{SiteID: "site-1"}, Resolver: resolver},
		info,
		nil,
		nil,
		prompter,
	)
	require.NoError(t, err)
	require.Len(t, args, 2)
	assert.Equal(t, "guided", prompter.choiceDefaults[0])
	var body []map[string]interface{}
	require.NoError(t, json.Unmarshal([]byte(args[1]), &body))
	assert.Equal(t, []map[string]interface{}{{
		"skuId":  "sku-1",
		"siteId": "site-1",
	}}, body)
}

func testGeneratedBodyFormKeepsWholeJSONEscapeHatch(t *testing.T) {
	t.Helper()
	info := appcli.GeneratedCommandInfo{
		Name:           "example create",
		HasRequestBody: true,
		BodyRootType:   "object",
		BodyFormFields: []appcli.GeneratedCommandBodyFormField{{
			JSONName: "nested",
			Required: true,
			Type:     "object",
		}},
	}
	prompter := &queuedGeneratedBodyPrompter{
		choices: []string{"json"},
		texts:   []string{`{"nested":{"custom":true}}`},
	}

	args, err := addGeneratedBodyFormWithPrompter(&Session{}, info, nil, map[string]string{"siteId": "site-1"}, prompter)
	require.NoError(t, err)
	assert.Equal(t, []string{"--data", `{"nested":{"custom":true}}`}, args)
}

func testGeneratedBodyFormRequiredBodyDoesNotOfferNone(t *testing.T) {
	t.Helper()
	info := generatedCommandInfoByName(t, "vpc-peering create")
	require.True(t, info.RequestBodyRequired)
	prompter := &queuedGeneratedBodyPrompter{
		choices: []string{"json"},
		texts:   []string{`{"siteId":"site-1","vpc1Id":"vpc-1","vpc2Id":"vpc-2"}`},
	}

	args, err := addGeneratedBodyFormWithPrompter(&Session{}, info, nil, nil, prompter)
	require.NoError(t, err)
	require.Len(t, args, 2)
	assert.Equal(t, []string{"guided", "json"}, prompter.choiceOptions[0])
	assert.Equal(t, "guided", prompter.choiceDefaults[0])
}

// TestGeneratedCommandInfosExposeBodyFormSchema verifies real request schemas
// retain required fields, array items, and enums so guided forms can construct
// supported requests.
func TestGeneratedCommandInfosExposeBodyFormSchema(t *testing.T) {
	byName := make(map[string]appcli.GeneratedCommandInfo, len(embeddedGeneratedCommandInfos))
	for _, info := range embeddedGeneratedCommandInfos {
		byName[info.Name] = info
	}

	association := byName["instance-type machine-association create"]
	assert.Equal(t, appcli.SchemaType("object"), association.BodyRootType)
	machineIDs := requireGeneratedBodyFormField(t, association, "machineIds")
	assert.True(t, machineIDs.Required)
	assert.Equal(t, appcli.SchemaType("array"), machineIDs.Type)
	assert.Equal(t, appcli.SchemaType("string"), machineIDs.ItemType)

	batch := byName["expected-machine batch-create"]
	assert.Equal(t, appcli.SchemaType("array"), batch.BodyRootType)
	rackID := requireGeneratedBodyFormField(t, batch, "rackId")
	assert.False(t, rackID.Required)
	assert.Equal(t, appcli.SchemaType("string"), rackID.Type)

	rackPower := byName["rack power-control-racks power-control-racks"]
	state := requireGeneratedBodyFormField(t, rackPower, "state")
	assert.Equal(t, []string{
		"On", "Off", "Cycle", "ForceOff", "ForceCycle", "ACPowerCycle",
		"on", "off", "cycle", "forceoff", "forcecycle", "acpowercycle",
	}, state.Enum)

	for _, commandName := range []string{
		// Creation must guide the requested interface's address family.
		"dpu-extension-service create",
		// Updates must guide the complete replacement list using their own schema.
		"dpu-extension-service update",
	} {
		t.Run(commandName, func(t *testing.T) {
			// Read the interface field from the actual embedded request schema.
			info := byName[commandName]
			interfaces := requireGeneratedBodyFormField(t, info, "serviceVpcInterfaces")

			// Preserve object items and their required enum for guided array input.
			assert.False(t, interfaces.Required)
			assert.Equal(t, appcli.SchemaType("array"), interfaces.Type)
			assert.Equal(t, appcli.SchemaType("object"), interfaces.ItemType)
			family := requireNestedGeneratedBodyFormField(t, interfaces, "addressFamily")
			assert.True(t, family.Required)
			assert.Equal(t, appcli.SchemaType("string"), family.Type)
			assert.Equal(t, []string{"IPv4", "IPv6"}, family.Enum)
		})
	}
}

// TestPromptGeneratedBodyField keeps read-only firmware types out of both write
// command names without changing shared metadata used by other operations.
// It also resolves nested service and VPC selections in guided deployment items.
func TestPromptGeneratedBodyField(t *testing.T) {
	firmware := generatedCommandInfoByName(t, "host-firmware-config update")
	otherOperation := firmware
	otherOperation.Name = "example update"
	otherOperation.OperationID = "example-update"
	writableChoices := []string{
		"BMC", "CEC", "UEFI", "NIC", "CpldMb", "CpldPdb", "HgxBmc",
		"CombinedBmcUefi", "GPU", "Cx7", "Drive",
	}

	cases := []struct {
		name      string
		info      appcli.GeneratedCommandInfo
		selection string
	}{
		// The concise alias and original generated command share one write policy.
		{name: "configuration alias", info: firmware, selection: "BMC"},
		{name: "original configuration command", info: generatedCommandInfoByName(t, "host-firmware-config or-update create"), selection: "BMC"},
		// A different operation keeps the same shared schema, including read-only values.
		{name: "other operation", info: otherOperation, selection: "Cx8"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			components := requireGeneratedBodyFormField(t, tc.info, "components")
			componentType := requireNestedGeneratedBodyFormField(t, components, "type")
			sharedChoices := append([]string(nil), componentType.Enum...)
			require.Contains(t, sharedChoices, "Cx8")
			wantChoices := writableChoices
			if tc.info.OperationID == otherOperation.OperationID {
				wantChoices = sharedChoices
			}
			prompter := &queuedGeneratedBodyPrompter{choices: []string{tc.selection}}

			value, supplied, err := promptGeneratedBodyField(&Session{}, tc.info, componentType, nil, prompter)

			require.NoError(t, err)
			assert.True(t, supplied)
			assert.Equal(t, tc.selection, value)
			assert.Equal(t, [][]string{wantChoices}, prompter.choiceOptions)
			assert.Equal(t, sharedChoices, componentType.Enum)
		})
	}
	t.Run("nested deployment service and VPC selectors", testGeneratedBodyFormRealSchemaResolvesNestedServiceAndVPCIDs)
}

func testGeneratedBodyFormRealSchemaPersistsSiteBeforeVPCSelectors(t *testing.T) {
	t.Helper()
	info := generatedCommandInfoByName(t, "vpc-peering create")
	require.True(t, info.RequestBodyRequired)

	cache := NewCache()
	resolver := NewResolver(cache)
	session := &Session{Cache: cache, Resolver: resolver}
	resolver.RegisterFetcher("site", func(context.Context) ([]NamedItem, error) {
		return []NamedItem{{
			Name:   "site-one",
			ID:     "site-1",
			Status: "Registered",
		}}, nil
	})
	var siteScopeAtVPCFetch []string
	resolver.RegisterFetcher("vpc", func(context.Context) ([]NamedItem, error) {
		siteScopeAtVPCFetch = append(siteScopeAtVPCFetch, session.Scope.SiteID)
		return []NamedItem{{
			Name:  "vpc-one",
			ID:    "vpc-1",
			Extra: map[string]string{"siteId": "site-1"},
		}}, nil
	})

	body, err := buildGeneratedBodyFormObject(
		session,
		info,
		nil,
		&queuedGeneratedBodyPrompter{},
	)
	require.NoError(t, err)
	assert.Equal(t, map[string]interface{}{
		"siteId": "site-1",
		"vpc1Id": "vpc-1",
		"vpc2Id": "vpc-1",
	}, body)
	assert.Equal(t, []string{"site-1", "site-1"}, siteScopeAtVPCFetch)
	assert.Equal(t, "site-1", session.Scope.SiteID)
	assert.Equal(t, "site-one", session.Scope.SiteName)
	assert.Empty(t, session.Scope.VpcID)
	assert.Empty(t, session.Scope.VpcName)
}

func testGeneratedTUICommandGuidedBodyResolvesNamesToIDs(t *testing.T) {
	t.Helper()
	type request struct {
		path  string
		query string
		body  string
	}
	requests := make(chan request, 4)
	vpcFetches := 0
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		requests <- request{path: r.URL.Path, query: r.URL.RawQuery, body: string(body)}
		w.Header().Set("Content-Type", "application/json")
		switch {
		case r.Method == http.MethodGet && r.URL.Path == "/v2/org/acme/nico/site":
			_, _ = io.WriteString(w, `[{"id":"site-1","name":"site-one","status":"Registered"}]`)
		case r.Method == http.MethodGet && r.URL.Path == "/v2/org/acme/nico/vpc":
			vpcFetches++
			if vpcFetches == 1 {
				_, _ = io.WriteString(w, `[{"id":"vpc-1","name":"vpc-one","siteId":"site-1"}]`)
			} else {
				_, _ = io.WriteString(w, `[{"id":"vpc-2","name":"vpc-two","siteId":"site-1"}]`)
			}
		case r.Method == http.MethodPost && r.URL.Path == "/v2/org/acme/nico/vpc-peering":
			w.WriteHeader(http.StatusCreated)
			_, _ = io.WriteString(w, `{"id":"peering-1"}`)
		default:
			http.NotFound(w, r)
		}
	}))
	defer server.Close()

	session := NewSession(
		appcli.NewClient(server.URL, "acme", "token", nil, false),
		"acme",
		"",
	)
	_, err := withStdin(t, "\ny\n", func() (string, error) {
		return "", runGeneratedTUICommand(
			session,
			generatedCommandInfoByName(t, "vpc-peering create"),
			nil,
		)
	})
	require.NoError(t, err)

	siteRequest := <-requests
	firstVPCRequest := <-requests
	secondVPCRequest := <-requests
	createRequest := <-requests
	assert.Equal(t, "/v2/org/acme/nico/site", siteRequest.path)
	assert.Equal(t, "/v2/org/acme/nico/vpc", firstVPCRequest.path)
	assert.Contains(t, firstVPCRequest.query, "siteId=site-1")
	assert.Equal(t, "/v2/org/acme/nico/vpc", secondVPCRequest.path)
	assert.Contains(t, secondVPCRequest.query, "siteId=site-1")
	assert.Equal(t, "/v2/org/acme/nico/vpc-peering", createRequest.path)
	assert.JSONEq(t, `{"siteId":"site-1","vpc1Id":"vpc-1","vpc2Id":"vpc-2"}`, createRequest.body)
	assert.Equal(t, "site-1", session.Scope.SiteID)
	assert.Empty(t, session.Scope.VpcID)
}

// testGeneratedBodyFormRealSchemaResolvesNestedServiceAndVPCIDs verifies that
// guided batch-create resolves service and VPC IDs from the real request schema,
// preventing serviceVpcIds from silently falling back to raw text.
func testGeneratedBodyFormRealSchemaResolvesNestedServiceAndVPCIDs(t *testing.T) {
	t.Helper()
	// Load the deployment fields from the batch-create schema to exercise nested selectors.
	info := generatedCommandInfoByName(t, "instance batch-create")
	deployments := requireGeneratedBodyFormField(t, info, "dpuExtensionServiceDeployments")
	require.Equal(t, appcli.SchemaType("object"), deployments.ItemType)
	require.NotEmpty(t, deployments.Properties)

	// Provide one service and one VPC so each resource can be selected without terminal input.
	cache := NewCache()
	resolver := NewResolver(cache)
	resolver.RegisterFetcher("dpu-extension-service", func(context.Context) ([]NamedItem, error) {
		return []NamedItem{{Name: "telemetry", ID: "service-1"}}, nil
	})
	resolver.RegisterFetcher("vpc", func(context.Context) ([]NamedItem, error) {
		return []NamedItem{{Name: "service-vpc", ID: "service-vpc-1"}}, nil
	})
	// Opt in to the service VPC selection and finish after one deployment.
	prompter := &queuedGeneratedBodyPrompter{
		choices:  []string{"guided"},
		confirms: []bool{true, false},
		texts:    []string{"V1-T1761856992374052"},
	}

	// Build a deployment through guided input to exercise both registered fetchers.
	value, set, err := promptGeneratedBodyField(
		&Session{Cache: cache, Resolver: resolver},
		info,
		deployments,
		map[string]string{"siteId": "site-1"},
		prompter,
	)
	// Verify both selected resource IDs and the entered version reach the deployment item.
	require.NoError(t, err)
	require.True(t, set)
	assert.Equal(t, []map[string]interface{}{{
		"dpuExtensionServiceId": "service-1",
		"serviceVpcIds":         []string{"service-vpc-1"},
		"version":               "V1-T1761856992374052",
	}}, value)
}

func TestGeneratedBodyFormRealSchemaUsesCanonicalAcronymResource(t *testing.T) {
	info := generatedCommandInfoByName(t, "vpc create")
	partition := requireGeneratedBodyFormField(t, info, "nvLinkLogicalPartitionId")

	cache := NewCache()
	resolver := NewResolver(cache)
	resolver.RegisterFetcher("nvlink-logical-partition", func(context.Context) ([]NamedItem, error) {
		return []NamedItem{{Name: "nvlink-partition-one", ID: "partition-1"}}, nil
	})
	prompter := &queuedGeneratedBodyPrompter{confirms: []bool{true}}

	value, set, err := promptGeneratedBodyField(
		&Session{Cache: cache, Resolver: resolver},
		info,
		partition,
		map[string]string{"siteId": "site-1"},
		prompter,
	)
	require.NoError(t, err)
	assert.True(t, set)
	assert.Equal(t, "partition-1", value)
}

func TestGeneratedBodyFormRealSchemaResolvesNestedInfiniBandPartition(t *testing.T) {
	info := generatedCommandInfoByName(t, "instance batch-create")
	interfaces := requireGeneratedBodyFormField(t, info, "infinibandInterfaces")
	partition := requireNestedGeneratedBodyFormField(t, interfaces, "partitionId")

	cache := NewCache()
	resolver := NewResolver(cache)
	resolver.RegisterFetcher("infiniband-partition", func(context.Context) ([]NamedItem, error) {
		return []NamedItem{{Name: "ib-partition-one", ID: "ib-partition-1"}}, nil
	})
	prompter := &queuedGeneratedBodyPrompter{confirms: []bool{true}}

	value, set, err := promptGeneratedBodyField(
		&Session{Cache: cache, Resolver: resolver},
		info,
		partition,
		map[string]string{"siteId": "site-1"},
		prompter,
	)
	require.NoError(t, err)
	assert.True(t, set)
	assert.Equal(t, "ib-partition-1", value)
}

func TestGeneratedBodyFormExactVpcIDPersistsScope(t *testing.T) {
	info := generatedCommandInfoByName(t, "instance batch-create")
	vpcID := requireGeneratedBodyFormField(t, info, "vpcId")

	cache := NewCache()
	cache.Set("site", []NamedItem{{Name: "site-one", ID: "site-1"}})
	resolver := NewResolver(cache)
	resolver.RegisterFetcher("vpc", func(context.Context) ([]NamedItem, error) {
		return []NamedItem{{
			Name:  "vpc-one",
			ID:    "vpc-1",
			Extra: map[string]string{"siteId": "site-1"},
		}}, nil
	})
	session := &Session{Cache: cache, Resolver: resolver}

	value, set, err := promptGeneratedBodyField(
		session,
		info,
		vpcID,
		map[string]string{"siteId": "site-1"},
		&queuedGeneratedBodyPrompter{},
	)
	require.NoError(t, err)
	assert.True(t, set)
	assert.Equal(t, "vpc-1", value)
	assert.Equal(t, "site-1", session.Scope.SiteID)
	assert.Equal(t, "site-one", session.Scope.SiteName)
	assert.Equal(t, "vpc-1", session.Scope.VpcID)
	assert.Equal(t, "vpc-one", session.Scope.VpcName)
}

func TestGeneratedBodyFormExpectedInventoryRackIDRemainsAuthored(t *testing.T) {
	info := generatedCommandInfoByName(t, "expected-machine create")
	rack := requireGeneratedBodyFormField(t, info, "rackId")

	fetches := 0
	cache := NewCache()
	resolver := NewResolver(cache)
	resolver.RegisterFetcher("rack", func(context.Context) ([]NamedItem, error) {
		fetches++
		return []NamedItem{{Name: "rack-resource", ID: "rack-uuid"}}, nil
	})
	prompter := &queuedGeneratedBodyPrompter{texts: []string{"rack-01"}}

	value, set, err := promptGeneratedBodyField(
		&Session{Cache: cache, Resolver: resolver},
		info,
		rack,
		map[string]string{"siteId": "site-1"},
		prompter,
	)
	require.NoError(t, err)
	assert.True(t, set)
	assert.Equal(t, "rack-01", value)
	assert.Zero(t, fetches)
}

func TestGeneratedBodyFormBatchUpdateIDSelectsExpectedMachine(t *testing.T) {
	info := generatedCommandInfoByName(t, "expected-machine batch-update")
	id := requireGeneratedBodyFormField(t, info, "id")
	require.False(t, id.Required, "the source schema omits required; form policy repairs it")

	cache := NewCache()
	resolver := NewResolver(cache)
	resolver.RegisterFetcher("expected-machine", func(context.Context) ([]NamedItem, error) {
		return []NamedItem{{Name: "expected-host-one", ID: "expected-machine-1"}}, nil
	})

	value, set, err := promptGeneratedBodyField(
		&Session{Cache: cache, Resolver: resolver},
		info,
		id,
		map[string]string{"siteId": "site-1"},
		&queuedGeneratedBodyPrompter{},
	)
	require.NoError(t, err)
	assert.True(t, set)
	assert.Equal(t, "expected-machine-1", value)
}

func TestGeneratedBodyFormAllocationResourceTypeChoosesResolver(t *testing.T) {
	info := generatedCommandInfoByName(t, "allocation create")
	constraints := requireGeneratedBodyFormField(t, info, "allocationConstraints")
	resourceTypeID := requireNestedGeneratedBodyFormField(t, constraints, "resourceTypeId")

	cache := NewCache()
	resolver := NewResolver(cache)
	resolver.RegisterFetcher("instance-type", func(context.Context) ([]NamedItem, error) {
		return []NamedItem{{Name: "gpu-large", ID: "instance-type-1"}}, nil
	})

	value, set, err := promptGeneratedBodyField(
		&Session{Cache: cache, Resolver: resolver},
		info,
		resourceTypeID,
		map[string]string{"resourceType": "InstanceType"},
		&queuedGeneratedBodyPrompter{},
	)
	require.NoError(t, err)
	assert.True(t, set)
	assert.Equal(t, "instance-type-1", value)
}

func TestGeneratedBodyFormBooleanEnumProducesJSONBoolean(t *testing.T) {
	info := generatedCommandInfoByName(t, "machine update")
	onlineRepair := requireGeneratedBodyFormField(t, info, "onlineRepair")
	acknowledgments := requireNestedGeneratedBodyFormField(t, onlineRepair, "acknowledgments")
	acceptRisk := requireNestedGeneratedBodyFormField(
		t,
		acknowledgments,
		"acceptDataCorruptionRisk",
	)
	require.Equal(t, appcli.SchemaType("boolean"), acceptRisk.Type)
	require.Equal(t, []string{"true"}, acceptRisk.Enum)

	value, set, err := promptGeneratedBodyField(
		&Session{},
		info,
		acceptRisk,
		nil,
		&queuedGeneratedBodyPrompter{choices: []string{"true"}},
	)
	require.NoError(t, err)
	assert.True(t, set)
	assert.Equal(t, true, value)
}

func TestGeneratedBodyFormTrayFilterResourceMappings(t *testing.T) {
	info := generatedCommandInfoByName(t, "tray power-control-trays power-control-trays")
	filter := requireGeneratedBodyFormField(t, info, "filter")

	cache := NewCache()
	resolver := NewResolver(cache)
	for _, resourceType := range []string{"tray", "rack"} {
		resourceType := resourceType
		resolver.RegisterFetcher(resourceType, func(context.Context) ([]NamedItem, error) {
			return []NamedItem{{Name: resourceType, ID: resourceType + "-1"}}, nil
		})
	}
	session := &Session{Cache: cache, Resolver: resolver}
	for _, testCase := range []struct {
		field        string
		resourceType string
	}{
		{field: "ids", resourceType: "tray"},
		{field: "rackId", resourceType: "rack"},
	} {
		field := requireNestedGeneratedBodyFormField(t, filter, testCase.field)
		descriptor, supported := generatedBodyFieldResourceDescriptor(
			session,
			info,
			field.JSONName,
			nil,
		)
		assert.True(t, supported, testCase.field)
		assert.Equal(t, testCase.resourceType, descriptor.ResourceType, testCase.field)
	}
}

func testGeneratedBodyFormRuleSelectorIsSupported(t *testing.T) {
	info := generatedCommandInfoByName(t, "tray power-control-trays power-control-trays")
	field := requireGeneratedBodyFormField(t, info, "ruleId")
	session := &Session{Resolver: NewResolver(NewCache())}

	descriptor, supported := generatedBodyFieldResourceDescriptor(
		session,
		info,
		field.JSONName,
		nil,
	)

	assert.True(t, supported)
	assert.Equal(t, "rule", descriptor.ResourceType)
}

func testGeneratedBodyFormRealSchemaUnscopedTrayFlowUsesSelectedSite(t *testing.T) {
	t.Helper()
	info := generatedCommandInfoByName(t, "tray power-control-trays power-control-trays")
	cache := NewCache()
	resolver := NewResolver(cache)
	session := &Session{Cache: cache, Resolver: resolver}
	resolver.RegisterFetcher("site", func(context.Context) ([]NamedItem, error) {
		return []NamedItem{{Name: "site-one", ID: "site-1"}}, nil
	})
	var siteScopeAtTrayFetch string
	resolver.RegisterFetcher("tray", func(context.Context) ([]NamedItem, error) {
		siteScopeAtTrayFetch = session.Scope.SiteID
		return []NamedItem{{Name: "tray-one", ID: "tray-1"}}, nil
	})
	for _, resourceType := range []string{"rack", "rule"} {
		resourceType := resourceType
		resolver.RegisterFetcher(resourceType, func(context.Context) ([]NamedItem, error) {
			return []NamedItem{{Name: resourceType, ID: resourceType + "-1"}}, nil
		})
	}
	prompter := &queuedGeneratedBodyPrompter{
		choices: []string{"skip", "guided", "on"},
		confirms: []bool{
			false, // executionMode (omitted; defaults to Strict)
			true,  // filter.ids
			false, // filter.rackId
			false, // filter.type
			false, // overrideReadinessCheck
			false, // ruleId
		},
		texts: []string{
			"", // filter.rackName
			"", // filter.slotId
		},
	}

	body, err := buildGeneratedBodyFormObject(session, info, nil, prompter)
	require.NoError(t, err)
	assert.Equal(t, map[string]interface{}{
		"filter": map[string]interface{}{
			"ids": []string{"tray-1"},
		},
		"siteId": "site-1",
		"state":  "on",
	}, body)
	assert.Equal(t, "site-1", siteScopeAtTrayFetch)
	assert.Equal(t, "site-1", session.Scope.SiteID)
	assert.Empty(t, session.Scope.VpcID)
}

func requireGeneratedBodyFormField(
	t *testing.T,
	info appcli.GeneratedCommandInfo,
	name string,
) appcli.GeneratedCommandBodyFormField {
	t.Helper()
	for _, field := range info.BodyFormFields {
		if field.JSONName == name {
			return field
		}
	}
	require.FailNow(t, "generated body form field not found", "%s: %s", info.Name, name)
	return appcli.GeneratedCommandBodyFormField{}
}

func requireNestedGeneratedBodyFormField(
	t *testing.T,
	parent appcli.GeneratedCommandBodyFormField,
	name string,
) appcli.GeneratedCommandBodyFormField {
	t.Helper()
	for _, field := range parent.Properties {
		if field.JSONName == name {
			return field
		}
	}
	require.FailNow(t, "nested generated body form field not found", "%s: %s", parent.JSONName, name)
	return appcli.GeneratedCommandBodyFormField{}
}

func generatedCommandInfoByName(t *testing.T, name string) appcli.GeneratedCommandInfo {
	t.Helper()
	for _, info := range embeddedGeneratedCommandInfos {
		if info.Name == name {
			return info
		}
	}
	require.FailNow(t, "generated command info not found", name)
	return appcli.GeneratedCommandInfo{}
}

func testGeneratedBodyFormPreservesSuppliedBody(t *testing.T) {
	t.Helper()
	for _, test := range []struct {
		name string
		args []string
	}{
		{name: "JSON", args: []string{"--data", `{"skuId":"authored-sku"}`}},
		{name: "field flag", args: []string{"--sku-id", "authored-sku"}},
	} {
		t.Run(test.name, func(t *testing.T) {
			info := generatedCommandInfoByName(t, "expected-machine update")
			resolver := NewResolver(NewCache())
			fetches := 0
			resolver.RegisterFetcher("sku", func(context.Context) ([]NamedItem, error) {
				fetches++
				return nil, errors.New("unexpected SKU fetch")
			})
			prompter := &queuedGeneratedBodyPrompter{}
			args, err := addGeneratedBodyFormWithPrompter(
				&Session{Resolver: resolver}, info, test.args,
				map[string]string{"siteId": "site-1"}, prompter,
			)
			require.NoError(t, err)
			assert.Equal(t, test.args, args)
			assert.Zero(t, fetches)
			assert.Empty(t, prompter.choiceOptions)
		})
	}
}

func testBuildGeneratedBodyFormObjectRestoresScopeAfterSKUFailure(t *testing.T) {
	t.Helper()
	originalScope := Scope{
		SiteID: "original-site", SiteName: "Original Site",
		VpcID: "original-vpc", VpcName: "Original VPC",
		LabelFilters: map[string]string{"rack": "rack-1"},
	}
	resolver := NewResolver(NewCache())
	session := &Session{Resolver: resolver, Scope: originalScope}
	fetchErr := errors.New("SKU lookup unavailable")
	var scopeAtFetch Scope
	fetches := 0
	resolver.RegisterFetcher("sku", func(context.Context) ([]NamedItem, error) {
		fetches++
		scopeAtFetch = session.Scope
		return nil, fetchErr
	})
	info := appcli.GeneratedCommandInfo{
		Name: "expected-machine update",
		BodyFormFields: []appcli.GeneratedCommandBodyFormField{{
			JSONName: "skuId", Type: "string", Required: true,
		}},
	}
	body, err := buildGeneratedBodyFormObject(
		session, info, map[string]string{"siteId": "machine-site"},
		&queuedGeneratedBodyPrompter{},
	)
	require.ErrorIs(t, err, fetchErr)
	assert.Nil(t, body)
	assert.Equal(t, 1, fetches)
	assert.Equal(t, "machine-site", scopeAtFetch.SiteID)
	assert.Empty(t, scopeAtFetch.SiteName)
	assert.Equal(t, originalScope, session.Scope)
}

func TestPromptGeneratedJSONField(t *testing.T) {
	info := requireGeneratedInfo(t, "tray firmware")
	for _, alias := range []string{"downloadCredentials", "authenticationData"} {
		t.Run(alias, func(t *testing.T) {
			var field appcli.GeneratedCommandBodyFormField
			for _, candidate := range info.BodyFormFields {
				if candidate.JSONName == alias {
					field = candidate
					break
				}
			}
			require.Equal(t, alias, field.JSONName)
			prompter := &queuedGeneratedBodyPrompter{secrets: []string{`{"shared":"synthetic-secret"}`}}
			got, included, err := promptGeneratedJSONField(field, alias, prompter)
			require.NoError(t, err)
			require.True(t, included)
			require.Equal(t, map[string]interface{}{"shared": "synthetic-secret"}, got)
			require.Empty(t, prompter.secrets)
		})
	}
}

func testGeneratedBodyFormFirmwareGuidedCredentials(t *testing.T) {
	t.Helper()
	info := generatedCommandInfoByName(t, "tray firmware-all")
	for _, tc := range []struct {
		name        string
		authChoices []string
		secrets     []string
		wantAuth    map[string]interface{}
	}{
		{"shared", []string{"guided", "skip"}, []string{"shared-value"}, map[string]interface{}{"shared": "shared-value"}},
		{"per-component", []string{"guided", "guided"}, []string{"", "switch-value", "", ""}, map[string]interface{}{"perComponent": map[string]interface{}{"nvswitch": "switch-value"}}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			choices := append([]string{"guided"}, tc.authChoices...)
			choices = append(choices, "skip", "skip", "skip") // device overrides, preferred alias, filter
			prompter := &queuedGeneratedBodyPrompter{
				choices: choices,
				confirms: []bool{
					false, // executionMode (omitted; defaults to Strict)
					false, // overrideReadinessCheck
					false, // overrideVersionCheck
					false, // targets
				},
				secrets: append([]string(nil), tc.secrets...),
				texts:   []string{"", "bundle-v1"}, // ruleId and version remain ordinary inputs
			}
			args, err := addGeneratedBodyFormWithPrompter(&Session{Scope: Scope{SiteID: "site-1"}}, info, nil, nil, prompter)
			require.NoError(t, err)
			require.Len(t, args, 2)
			require.Equal(t, "--data", args[0])
			var body map[string]interface{}
			require.NoError(t, json.Unmarshal([]byte(args[1]), &body))
			require.Equal(t, map[string]interface{}{"siteId": "site-1", "version": "bundle-v1", "authenticationData": tc.wantAuth}, body)
			require.Empty(t, prompter.confirms)
			require.Empty(t, prompter.secrets)
			require.Empty(t, prompter.texts)
			require.Empty(t, prompter.choices)
		})
	}
}

func testGeneratedBodyFormSensitiveNestedArrays(t *testing.T) {
	t.Helper()
	info := appcli.GeneratedCommandInfo{
		Name: "example create", BodyRootType: "object",
		BodyFormFields: []appcli.GeneratedCommandBodyFormField{
			{JSONName: "credentials", Type: "array", ItemType: "object", Properties: []appcli.GeneratedCommandBodyFormField{
				{JSONName: "entries", Type: "array", ItemType: "object", Properties: []appcli.GeneratedCommandBodyFormField{
					{JSONName: "details", Type: "object"},
					{JSONName: "values", Type: "array", ItemType: "string"},
				}},
			}},
			{JSONName: "name", Type: "string"},
		},
	}
	prompter := &queuedGeneratedBodyPrompter{
		choices: []string{"guided", "guided", "json"}, confirms: []bool{false, false},
		secrets: []string{`{"value":"nested-value"}`, "first-value,second-value"},
		texts:   []string{"visible-name"},
	}
	body, err := buildGeneratedBodyFormObject(nil, info, nil, prompter)
	require.NoError(t, err)
	require.Equal(t, map[string]interface{}{
		"credentials": []map[string]interface{}{{"entries": []map[string]interface{}{{
			"details": map[string]interface{}{"value": "nested-value"},
			"values":  []interface{}{"first-value", "second-value"},
		}}}},
		"name": "visible-name",
	}, body)
	require.Empty(t, prompter.secrets)
	require.Empty(t, prompter.texts)
	require.Empty(t, prompter.choices)
}

func testGeneratedBodyFieldResourceDescriptor_AutomationRuleBinding(t *testing.T) {
	const siteID = "550e8400-e29b-41d4-a716-446655440000"
	const policyID = "63f1c140-81c9-4711-8c3a-1664aaed2cd9"
	builtIn := map[string]any{"id": "builtin-policy", "name": "Built-in policy", "enabled": true, "readOnly": true}
	disabled := map[string]any{"id": policyID, "name": "Staged policy", "enabled": false, "readOnly": false}
	enabled := map[string]any{"id": policyID, "name": "Active policy", "enabled": true, "readOnly": false}
	for _, test := range []struct {
		name     string
		command  string
		policies []map[string]any
		wantErr  string
	}{
		{name: "Site binding permits disabled persisted policy", command: "task automation rule binding create", policies: []map[string]any{builtIn, disabled}},
		{name: "Binding update permits disabled persisted policy", command: "task automation rule binding update", policies: []map[string]any{builtIn, disabled}},
		{name: "Rack binding permits enabled persisted policy", command: "task automation rule binding create", policies: []map[string]any{builtIn, enabled}},
		{name: "built-in only", command: "task automation rule binding create", policies: []map[string]any{builtIn}, wantErr: "no bindable task automation rules available; create a rule before binding"},
		{name: "empty catalog", command: "task automation rule binding create", policies: []map[string]any{}, wantErr: "no bindable task automation rules available; create a rule before binding"},
	} {
		t.Run(test.name, func(t *testing.T) {
			var requests atomic.Int64
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				requests.Add(1)
				assert.Equal(t, "/v2/org/acme/nico/task/automation/rule", r.URL.Path)
				assert.Equal(t, siteID, r.URL.Query().Get("siteId"))
				assert.False(t, r.URL.Query().Has("enabled"))
				w.Header().Set("Content-Type", "application/json")
				assert.NoError(t, json.NewEncoder(w).Encode(test.policies))
			}))
			defer server.Close()
			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Scope.SiteID = "another-site"
			session.Cache.Set("automation-rule", []NamedItem{{ID: "stale-policy", Name: "Staged policy"}})
			info := generatedCommandInfoByName(t, test.command)
			field := requireGeneratedBodyFormField(t, info, "ruleId")
			values := map[string]string{"siteId": siteID}
			descriptor, supported := generatedBodyFieldResourceDescriptor(session, info, field.JSONName, values)
			require.True(t, supported)
			assert.Equal(t, "automation-rule", descriptor.ResourceType)
			assert.Equal(t, "siteId", descriptor.ScopeParameter)
			assert.True(t, descriptor.BindableRulesOnly)
			var value any
			var set bool
			var err error
			_ = captureStdout(func() {
				value, set, err = promptGeneratedBodyField(session, info, field, values, &queuedGeneratedBodyPrompter{})
			})
			assert.Equal(t, int64(1), requests.Load())
			assert.Equal(t, "another-site", session.Scope.SiteID)
			if test.wantErr != "" {
				require.EqualError(t, err, test.wantErr)
				assert.False(t, set)
				assert.Nil(t, value)
				return
			}
			require.NoError(t, err)
			assert.True(t, set)
			assert.Equal(t, policyID, value)
		})
	}
}

func TestGeneratedBodyFieldResourceDescriptor(t *testing.T) {
	for _, test := range []struct {
		name string
		run  func(*testing.T)
	}{
		{name: "operation rule", run: testGeneratedBodyFormRuleSelectorIsSupported},
		{name: "task automation rule uses body Site", run: testGeneratedBodyFieldResourceDescriptor_AutomationRuleBinding},
	} {
		t.Run(test.name, test.run)
	}
}
