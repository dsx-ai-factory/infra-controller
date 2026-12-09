// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"encoding/json"
	"testing"
	"time"

	"github.com/santhosh-tekuri/jsonschema/v6"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/types/known/timestamppb"
	"gopkg.in/yaml.v3"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	"github.com/NVIDIA/infra-controller/rest-api/openapi"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

const testAttestationSiteID = "00000000-0000-0000-0000-000000000001"

func allowlist(matchers ...APIComponentIDMatch) *APIAttesterSelection {
	return &APIAttesterSelection{Mode: AttesterSelectionModeAllowlist, ComponentIDs: matchers}
}

func exact(s string) APIComponentIDMatch  { return APIComponentIDMatch{Exact: &s} }
func prefix(s string) APIComponentIDMatch { return APIComponentIDMatch{Prefix: &s} }

func TestAPIAttestationProfileCreateRequest_Validate(t *testing.T) {
	valid := APIAttestationProfileCreateRequest{SiteID: testAttestationSiteID, HardwareClass: "nvidia_gb200", Selection: allowlist(exact("VERA_CPU_0"))}
	cases := []struct {
		name    string
		mutate  func(*APIAttestationProfileCreateRequest)
		wantErr string
	}{
		{name: "valid class", mutate: func(*APIAttestationProfileCreateRequest) {}},
		{name: "any class", mutate: func(r *APIAttestationProfileCreateRequest) { r.HardwareClass = AttestationAnyHardwareClass }},
		{name: "any set to None needs no acknowledgement", mutate: func(r *APIAttestationProfileCreateRequest) {
			r.HardwareClass = AttestationAnyHardwareClass
			r.Selection = &APIAttesterSelection{Mode: AttesterSelectionModeNone}
		}},
		{name: "literal backslash u0000 is allowed", mutate: func(r *APIAttestationProfileCreateRequest) { r.Selection = allowlist(exact(`VERA\u0000`)) }},
		{name: "missing site", mutate: func(r *APIAttestationProfileCreateRequest) { r.SiteID = "" }, wantErr: "siteId"},
		{name: "invalid class", mutate: func(r *APIAttestationProfileCreateRequest) { r.HardwareClass = "NVIDIA_gb200" }, wantErr: "hardwareClass"},
		{name: "class with three fields", mutate: func(r *APIAttestationProfileCreateRequest) { r.HardwareClass = "a_b_c" }, wantErr: "hardwareClass"},
		{name: "missing selection", mutate: func(r *APIAttestationProfileCreateRequest) { r.Selection = nil }, wantErr: "selection"},
		{name: "unknown mode", mutate: func(r *APIAttestationProfileCreateRequest) { r.Selection.Mode = "Some" }, wantErr: "mode"},
		{name: "allowlist without matchers", mutate: func(r *APIAttestationProfileCreateRequest) { r.Selection = allowlist() }, wantErr: "componentIds"},
		{name: "All with matchers", mutate: func(r *APIAttestationProfileCreateRequest) {
			r.Selection = &APIAttesterSelection{Mode: AttesterSelectionModeAll, ComponentIDs: []APIComponentIDMatch{exact("x")}}
		}, wantErr: "componentIds"},
		{name: "matcher with both arms", mutate: func(r *APIAttestationProfileCreateRequest) {
			a, b := "a", "b"
			r.Selection = allowlist(APIComponentIDMatch{Exact: &a, Prefix: &b})
		}, wantErr: "exactly one"},
		{name: "matcher with no arm", mutate: func(r *APIAttestationProfileCreateRequest) { r.Selection = allowlist(APIComponentIDMatch{}) }, wantErr: "exactly one"},
		{name: "empty prefix", mutate: func(r *APIAttestationProfileCreateRequest) { r.Selection = allowlist(prefix("")) }, wantErr: "prefix"},
		{name: "decoded NUL in prefix", mutate: func(r *APIAttestationProfileCreateRequest) { r.Selection = allowlist(prefix("VERA\x00")) }, wantErr: "U+0000"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			req := valid
			sel := *valid.Selection
			req.Selection = &sel
			tc.mutate(&req)
			err := req.Validate()
			if tc.wantErr == "" {
				require.NoError(t, err)
				return
			}
			require.Error(t, err)
			assert.Contains(t, err.Error(), tc.wantErr)
		})
	}
}

func TestAPIComponentIDMatch_OpenAPISchema(t *testing.T) {
	request := testRackPowerSchema(t, "ComponentIdMatchRequest")
	response := testRackPowerSchema(t, "ComponentIdMatch")
	cases := []struct {
		name         string
		body         string
		wantRequest  bool
		wantResponse bool
	}{
		{name: "exact only", body: `{"exact":"GPU0"}`, wantRequest: true},
		{name: "prefix only", body: `{"prefix":"GPU"}`, wantRequest: true},
		{name: "exact with null prefix", body: `{"exact":"GPU0","prefix":null}`, wantRequest: true, wantResponse: true},
		{name: "prefix with null exact", body: `{"exact":null,"prefix":"GPU"}`, wantRequest: true, wantResponse: true},
		{name: "both set", body: `{"exact":"GPU0","prefix":"GPU"}`},
		{name: "both null", body: `{"exact":null,"prefix":null}`},
		{name: "neither", body: `{}`},
		{name: "empty exact", body: `{"exact":"","prefix":null}`},
		{name: "NUL exact", body: `{"exact":"GPU\u0000","prefix":null}`, wantResponse: true},
		{name: "NUL prefix", body: `{"exact":null,"prefix":"GPU\u0000"}`, wantResponse: true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var doc any
			require.NoError(t, json.Unmarshal([]byte(tc.body), &doc))
			assert.Equal(t, tc.wantRequest, request.Validate(doc) == nil, "request schema")
			assert.Equal(t, tc.wantResponse, response.Validate(doc) == nil, "response schema")

			var m APIComponentIDMatch
			require.NoError(t, json.Unmarshal([]byte(tc.body), &m))
			assert.Equal(t, tc.wantRequest, m.Validate() == nil, "Validate")
			if !tc.wantRequest {
				return
			}
			var stored APIComponentIDMatch
			require.NoError(t, stored.FromProto(m.ToProto()))
			data, err := json.Marshal(stored)
			require.NoError(t, err)
			var reply any
			require.NoError(t, json.Unmarshal(data, &reply))
			assert.NoError(t, response.Validate(reply), "Core reply")
		})
	}
}

func TestAttestationIfVersionMatch_OpenAPISchema(t *testing.T) {
	update := testRackPowerSchema(t, "AttestationProfileUpdateRequest")
	body := map[string]any{
		"siteId":         testAttestationSiteID,
		"selection":      map[string]any{"mode": "None"},
		"ifVersionMatch": "V1",
	}
	assert.NoError(t, update.Validate(body))
	body["ifVersionMatch"] = "V\x001"
	assert.Error(t, update.Validate(body))

	deleted := attestationQuerySchema(t, "delete-attestation-profile", "ifVersionMatch")
	assert.NoError(t, deleted.Validate("V1"))
	assert.Error(t, deleted.Validate("V\x001"))
	assert.Error(t, deleted.Validate(""))
}

// attestationQuerySchema compiles one query-parameter schema from the published contract.
func attestationQuerySchema(t *testing.T, operationID, name string) *jsonschema.Schema {
	t.Helper()
	var document map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &document))
	var paramSchema any
	for _, item := range document["paths"].(map[string]any) {
		for _, method := range []string{"get", "post", "patch", "delete"} {
			operation, ok := item.(map[string]any)[method].(map[string]any)
			if !ok || operation["operationId"] != operationID {
				continue
			}
			for _, param := range operation["parameters"].([]any) {
				fields := param.(map[string]any)
				if fields["name"] == name {
					paramSchema = fields["schema"]
				}
			}
		}
	}
	require.NotNil(t, paramSchema)
	compiler := jsonschema.NewCompiler()
	compiler.DefaultDraft(jsonschema.Draft2020)
	const loc = "file:///attestation-query.json"
	require.NoError(t, compiler.AddResource(loc, paramSchema))
	schema, err := compiler.Compile(loc)
	require.NoError(t, err)
	return schema
}

func TestAPIAttesterSelection_OpenAPISchema(t *testing.T) {
	request := testRackPowerSchema(t, "AttesterSelectionRequest")
	response := testRackPowerSchema(t, "AttesterSelection")
	matcher := `[{"exact":null,"prefix":"GPU"}]`
	cases := []struct {
		name         string
		body         string
		wantRequest  bool
		wantResponse bool
	}{
		{name: "none omitted", body: `{"mode":"None"}`, wantRequest: true},
		{name: "none empty", body: `{"mode":"None","componentIds":[]}`, wantRequest: true, wantResponse: true},
		{name: "all empty", body: `{"mode":"All","componentIds":[]}`, wantRequest: true, wantResponse: true},
		{name: "allowlist one", body: `{"mode":"Allowlist","componentIds":` + matcher + `}`, wantRequest: true, wantResponse: true},
		{name: "denylist one", body: `{"mode":"Denylist","componentIds":` + matcher + `}`, wantRequest: true, wantResponse: true},
		{name: "all with matcher", body: `{"mode":"All","componentIds":` + matcher + `}`},
		{name: "none with matcher", body: `{"mode":"None","componentIds":` + matcher + `}`},
		{name: "allowlist empty", body: `{"mode":"Allowlist","componentIds":[]}`},
		{name: "denylist omitted", body: `{"mode":"Denylist"}`},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var doc any
			require.NoError(t, json.Unmarshal([]byte(tc.body), &doc))
			assert.Equal(t, tc.wantRequest, request.Validate(doc) == nil, "request schema")
			assert.Equal(t, tc.wantResponse, response.Validate(doc) == nil, "response schema")

			var s APIAttesterSelection
			require.NoError(t, json.Unmarshal([]byte(tc.body), &s))
			assert.Equal(t, tc.wantRequest, s.Validate() == nil, "Validate")
			if !tc.wantRequest {
				return
			}
			var stored APIAttesterSelection
			require.NoError(t, stored.FromProto(s.ToProto()))
			data, err := json.Marshal(stored)
			require.NoError(t, err)
			var reply any
			require.NoError(t, json.Unmarshal(data, &reply))
			assert.NoError(t, response.Validate(reply), "Core reply")
		})
	}
}

func TestAPIAttestationProfileListRequest_ValidatePage(t *testing.T) {
	one := 1
	zero := 0
	order := AttestationProfileOrderByHardwareClassAsc
	cases := []struct {
		name     string
		page     pagination.PageRequest
		wantErr  string
		wantNum  int
		wantSize int
	}{
		{name: "omitted values use defaults", page: pagination.PageRequest{}, wantNum: 1, wantSize: 20},
		{name: "explicit page", page: pagination.PageRequest{PageNumber: &one, PageSize: &one, OrderByStr: &order}, wantNum: 1, wantSize: 1},
		{name: "zero page number", page: pagination.PageRequest{PageNumber: &zero}, wantErr: "pageNumber"},
		{name: "zero page size", page: pagination.PageRequest{PageSize: &zero}, wantErr: "pageSize"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			req := APIAttestationProfileListRequest{Page: tc.page}
			err := req.ValidatePage()
			if tc.wantErr != "" {
				require.Error(t, err)
				assert.Contains(t, err.Error(), tc.wantErr)
				return
			}
			require.NoError(t, err)
			require.NotNil(t, req.Page.PageNumber)
			require.NotNil(t, req.Page.PageSize)
			assert.Equal(t, tc.wantNum, *req.Page.PageNumber)
			assert.Equal(t, tc.wantSize, *req.Page.PageSize)
		})
	}
}

func TestAPIAttestationProfileCreateRequest_ToProto(t *testing.T) {
	req := APIAttestationProfileCreateRequest{
		SiteID:        testAttestationSiteID,
		HardwareClass: "nvidia_gb200",
		Selection:     &APIAttesterSelection{Mode: AttesterSelectionModeDenylist, ComponentIDs: []APIComponentIDMatch{exact("A"), prefix("B")}},
	}
	p := req.ToProto()
	assert.Equal(t, "nvidia_gb200", p.GetHardwareClass())
	assert.Equal(t, corev1.AttesterSelectionMode_ATTESTER_SELECTION_MODE_DENYLIST, p.GetSelection().GetMode())
	require.Len(t, p.GetSelection().GetComponentIds(), 2)
	assert.Equal(t, "A", p.GetSelection().GetComponentIds()[0].GetExact())
	assert.Equal(t, "B", p.GetSelection().GetComponentIds()[1].GetPrefix())
}

func TestAPIAttestationProfileUpdateRequest_Validate(t *testing.T) {
	cases := []struct {
		name    string
		req     APIAttestationProfileUpdateRequest
		wantErr string
	}{
		{name: "valid", req: APIAttestationProfileUpdateRequest{SiteID: testAttestationSiteID, HardwareClass: "nvidia_gb200", Selection: allowlist(exact("A")), IfVersionMatch: cutil.GetPtr("V1-T1")}},
		{name: "missing version", req: APIAttestationProfileUpdateRequest{SiteID: testAttestationSiteID, HardwareClass: "nvidia_gb200", Selection: allowlist(exact("A"))}, wantErr: "ifVersionMatch"},
		{name: "empty version", req: APIAttestationProfileUpdateRequest{SiteID: testAttestationSiteID, HardwareClass: "nvidia_gb200", Selection: allowlist(exact("A")), IfVersionMatch: cutil.GetPtr("")}, wantErr: "ifVersionMatch"},
		{name: "decoded NUL in version", req: APIAttestationProfileUpdateRequest{SiteID: testAttestationSiteID, HardwareClass: "nvidia_gb200", Selection: allowlist(exact("A")), IfVersionMatch: cutil.GetPtr("V1\x00")}, wantErr: "U+0000"},
		{name: "any to None without acknowledgement", req: APIAttestationProfileUpdateRequest{SiteID: testAttestationSiteID, HardwareClass: AttestationAnyHardwareClass, Selection: &APIAttesterSelection{Mode: AttesterSelectionModeNone}, IfVersionMatch: cutil.GetPtr("V1")}, wantErr: "acknowledgeFallbackImpact"},
		{name: "any to None acknowledged", req: APIAttestationProfileUpdateRequest{SiteID: testAttestationSiteID, HardwareClass: AttestationAnyHardwareClass, Selection: &APIAttesterSelection{Mode: AttesterSelectionModeNone}, IfVersionMatch: cutil.GetPtr("V1"), AcknowledgeFallbackImpact: true}},
		{name: "class to None needs no acknowledgement", req: APIAttestationProfileUpdateRequest{SiteID: testAttestationSiteID, HardwareClass: "nvidia_gb200", Selection: &APIAttesterSelection{Mode: AttesterSelectionModeNone}, IfVersionMatch: cutil.GetPtr("V1")}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			err := tc.req.Validate()
			if tc.wantErr == "" {
				require.NoError(t, err)
				assert.Equal(t, *tc.req.IfVersionMatch, tc.req.ToProto().GetIfVersionMatch())
				return
			}
			require.Error(t, err)
			assert.Contains(t, err.Error(), tc.wantErr)
		})
	}
}

func TestAPIAttestationProfileDeleteRequest_Validate(t *testing.T) {
	cases := []struct {
		name    string
		req     APIAttestationProfileDeleteRequest
		wantErr string
	}{
		{name: "valid", req: APIAttestationProfileDeleteRequest{SiteID: testAttestationSiteID, HardwareClass: "nvidia_gb200", IfVersionMatch: cutil.GetPtr("V1")}},
		{name: "missing version", req: APIAttestationProfileDeleteRequest{SiteID: testAttestationSiteID, HardwareClass: "nvidia_gb200"}, wantErr: "ifVersionMatch"},
		{name: "decoded NUL in version", req: APIAttestationProfileDeleteRequest{SiteID: testAttestationSiteID, HardwareClass: "nvidia_gb200", IfVersionMatch: cutil.GetPtr("\x00")}, wantErr: "U+0000"},
		{name: "any without acknowledgement", req: APIAttestationProfileDeleteRequest{SiteID: testAttestationSiteID, HardwareClass: AttestationAnyHardwareClass, IfVersionMatch: cutil.GetPtr("V1")}, wantErr: "acknowledgeFallbackImpact"},
		{name: "any acknowledged", req: APIAttestationProfileDeleteRequest{SiteID: testAttestationSiteID, HardwareClass: AttestationAnyHardwareClass, IfVersionMatch: cutil.GetPtr("V1"), AcknowledgeFallbackImpact: true}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			err := tc.req.Validate()
			if tc.wantErr == "" {
				require.NoError(t, err)
				return
			}
			require.Error(t, err)
			assert.Contains(t, err.Error(), tc.wantErr)
		})
	}
}

func TestAPIAttestationProfile_FromProto(t *testing.T) {
	updated := time.Date(2026, 11, 20, 10, 0, 0, 0, time.UTC)
	valid := func() *corev1.AttestationProfile {
		return &corev1.AttestationProfile{
			HardwareClass: "nvidia_gb200",
			Version:       "V2-T1",
			UpdatedAt:     timestamppb.New(updated),
			UpdatedBy:     "elektra-site-agent",
			Selection: &corev1.AttesterSelection{
				Mode:         corev1.AttesterSelectionMode_ATTESTER_SELECTION_MODE_ALLOWLIST,
				ComponentIds: []*corev1.ComponentIdMatch{{Pattern: &corev1.ComponentIdMatch_Exact{Exact: "VERA_CPU_0"}}},
			},
		}
	}
	cases := []struct {
		name    string
		mutate  func(*corev1.AttestationProfile)
		wantErr string
	}{
		{name: "valid", mutate: func(*corev1.AttestationProfile) {}},
		{name: "empty reply", mutate: func(p *corev1.AttestationProfile) { *p = corev1.AttestationProfile{} }, wantErr: "hardware class"},
		{name: "other class", mutate: func(p *corev1.AttestationProfile) { p.HardwareClass = "nvidia_gb300" }, wantErr: "not \"nvidia_gb200\""},
		{name: "no version", mutate: func(p *corev1.AttestationProfile) { p.Version = "" }, wantErr: "version"},
		{name: "no update time", mutate: func(p *corev1.AttestationProfile) { p.UpdatedAt = nil }, wantErr: "update time"},
		{name: "unspecified mode", mutate: func(p *corev1.AttestationProfile) { p.Selection.Mode = 0 }, wantErr: "mode"},
		{name: "unknown mode", mutate: func(p *corev1.AttestationProfile) { p.Selection.Mode = 99 }, wantErr: "mode"},
		{name: "matcher without pattern", mutate: func(p *corev1.AttestationProfile) {
			p.Selection.ComponentIds = []*corev1.ComponentIdMatch{{}}
		}, wantErr: "no pattern"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			p := valid()
			tc.mutate(p)
			var got APIAttestationProfile
			err := got.FromProtoForClass("nvidia_gb200", p)
			if tc.wantErr != "" {
				require.Error(t, err)
				assert.Contains(t, err.Error(), tc.wantErr)
				assert.Equal(t, APIAttestationProfile{}, got)
				return
			}
			require.NoError(t, err)
			body, err := json.Marshal(got)
			require.NoError(t, err)
			assert.JSONEq(t, `{
				"hardwareClass":"nvidia_gb200","version":"V2-T1","updatedAt":"2026-11-20T10:00:00Z","updatedBy":"elektra-site-agent",
				"selection":{"mode":"Allowlist","componentIds":[{"exact":"VERA_CPU_0","prefix":null}]}
			}`, string(body))
		})
	}
}

func TestAPIAttestationCoverage_FromProto(t *testing.T) {
	none := corev1.AttesterSelectionMode_ATTESTER_SELECTION_MODE_NONE
	all := corev1.AttesterSelectionMode_ATTESTER_SELECTION_MODE_ALL
	cases := []struct {
		name     string
		reply    *corev1.GetAttestationCoverageResponse
		wantJSON string
		wantErr  string
	}{
		{
			name:     "empty report",
			reply:    &corev1.GetAttestationCoverageResponse{},
			wantJSON: `{"entries":[],"anyProfileMode":null}`,
		},
		{
			name: "keeps zero-count and unclassified entries in order",
			reply: &corev1.GetAttestationCoverageResponse{
				AnyProfileMode: &none,
				Entries: []*corev1.AttestationCoverageEntry{
					{HardwareClass: "nvidia_gb200", ExploredEndpoints: 0, Coverage: corev1.AttestationCoverage_ATTESTATION_COVERAGE_OWN_PROFILE, Mode: &all,
						AttesterSets: []*corev1.AttesterSet{{Digest: "abc", ReportingEndpoints: 0, Attesters: 0}}},
					{HardwareClass: "", ExploredEndpoints: 3, Coverage: corev1.AttestationCoverage_ATTESTATION_COVERAGE_ANY_FALLBACK, Mode: &none},
				},
			},
			wantJSON: `{"anyProfileMode":"None","entries":[
				{"hardwareClass":"nvidia_gb200","exploredEndpoints":0,"coverage":"OwnProfile","mode":"All","attesterSets":[{"digest":"abc","reportingEndpoints":0,"attesters":0}]},
				{"hardwareClass":"","exploredEndpoints":3,"coverage":"AnyFallback","mode":"None","attesterSets":[]}
			]}`,
		},
		{
			name: "no any profile leaves an unrecorded class without a mode",
			reply: &corev1.GetAttestationCoverageResponse{Entries: []*corev1.AttestationCoverageEntry{
				{HardwareClass: "nvidia_gb200", Coverage: corev1.AttestationCoverage_ATTESTATION_COVERAGE_NO_PROFILE},
				{HardwareClass: "", ExploredEndpoints: 1, Coverage: corev1.AttestationCoverage_ATTESTATION_COVERAGE_CLASS_NOT_RECORDED},
			}},
			wantJSON: `{"anyProfileMode":null,"entries":[
				{"hardwareClass":"nvidia_gb200","exploredEndpoints":0,"coverage":"NoProfile","mode":null,"attesterSets":[]},
				{"hardwareClass":"","exploredEndpoints":1,"coverage":"ClassNotRecorded","mode":null,"attesterSets":[]}
			]}`,
		},
		{
			name: "no profile with a mode",
			reply: &corev1.GetAttestationCoverageResponse{Entries: []*corev1.AttestationCoverageEntry{{
				HardwareClass: "nvidia_gb200", Coverage: corev1.AttestationCoverage_ATTESTATION_COVERAGE_NO_PROFILE, Mode: &all,
			}}},
			wantErr: "does not match",
		},
		{
			name: "own profile without a mode",
			reply: &corev1.GetAttestationCoverageResponse{Entries: []*corev1.AttestationCoverageEntry{{
				HardwareClass: "nvidia_gb200", Coverage: corev1.AttestationCoverage_ATTESTATION_COVERAGE_OWN_PROFILE,
			}}},
			wantErr: "does not match",
		},
		{
			name: "any fallback without a mode",
			reply: &corev1.GetAttestationCoverageResponse{Entries: []*corev1.AttestationCoverageEntry{{
				HardwareClass: "nvidia_gb200", Coverage: corev1.AttestationCoverage_ATTESTATION_COVERAGE_ANY_FALLBACK,
			}}},
			wantErr: "does not match",
		},
		{
			name: "class not recorded with a mode",
			reply: &corev1.GetAttestationCoverageResponse{Entries: []*corev1.AttestationCoverageEntry{{
				HardwareClass: "", Coverage: corev1.AttestationCoverage_ATTESTATION_COVERAGE_CLASS_NOT_RECORDED, Mode: &all,
			}}},
			wantErr: "does not match",
		},
		{
			name:    "unspecified coverage",
			reply:   &corev1.GetAttestationCoverageResponse{Entries: []*corev1.AttestationCoverageEntry{{HardwareClass: "a_b"}}},
			wantErr: "coverage",
		},
		{
			name:    "unknown fallback mode",
			reply:   &corev1.GetAttestationCoverageResponse{AnyProfileMode: (*corev1.AttesterSelectionMode)(cutil.GetPtr(int32(9)))},
			wantErr: "mode",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var got APIAttestationCoverage
			err := got.FromProto(tc.reply)
			if tc.wantErr != "" {
				require.Error(t, err)
				assert.Contains(t, err.Error(), tc.wantErr)
				return
			}
			require.NoError(t, err)
			body, err := json.Marshal(got)
			require.NoError(t, err)
			assert.JSONEq(t, tc.wantJSON, string(body))
		})
	}
}

const testAttestationJobID = "4f0c6f0e-7f1d-4a43-9a52-6a1f6f4c0b11"

func TestAPIAttestationJobListRequest_ToProto(t *testing.T) {
	status := func(s AttestationStatus) *AttestationStatus { return &s }
	strPtr := func(s string) *string { return &s }
	cases := []struct {
		name         string
		req          APIAttestationJobListRequest
		wantErr      string
		wantSelector corev1.SpdmListAttestationRequestSelector
	}{
		{name: "default is in progress", req: APIAttestationJobListRequest{SiteID: testAttestationSiteID}, wantSelector: corev1.SpdmListAttestationRequestSelector_SPDM_LIST_IN_PROGRESS},
		{name: "waived", req: APIAttestationJobListRequest{SiteID: testAttestationSiteID, Status: status(AttestationStatusWaived)}, wantSelector: corev1.SpdmListAttestationRequestSelector_SPDM_LIST_WAIVED},
		{name: "failed", req: APIAttestationJobListRequest{SiteID: testAttestationSiteID, Status: status(AttestationStatusFailed)}, wantSelector: corev1.SpdmListAttestationRequestSelector_SPDM_LIST_FAILED},
		{name: "passed selector differs from passed verdict number", req: APIAttestationJobListRequest{SiteID: testAttestationSiteID, Status: status(AttestationStatusPassed)}, wantSelector: corev1.SpdmListAttestationRequestSelector_SPDM_LIST_PASSED},
		{name: "unknown status", req: APIAttestationJobListRequest{SiteID: testAttestationSiteID, Status: status("Cancelled")}, wantErr: "status"},
		{name: "empty status", req: APIAttestationJobListRequest{SiteID: testAttestationSiteID, Status: status("")}, wantErr: "status"},
		{name: "invalid site", req: APIAttestationJobListRequest{SiteID: "x"}, wantErr: "siteId"},
		{name: "other order", req: APIAttestationJobListRequest{SiteID: testAttestationSiteID, OrderBy: strPtr("JOB_ID_DESC")}, wantErr: "orderBy"},
		{name: "empty order", req: APIAttestationJobListRequest{SiteID: testAttestationSiteID, OrderBy: strPtr("")}, wantErr: "orderBy"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			err := tc.req.Validate()
			if tc.wantErr != "" {
				require.Error(t, err)
				assert.Contains(t, err.Error(), tc.wantErr)
				return
			}
			require.NoError(t, err)
			assert.Equal(t, tc.wantSelector, tc.req.ToProto().GetSelector())
		})
	}
}

func TestAPIAttestationJobList_FromProto(t *testing.T) {
	cases := []struct {
		name     string
		reply    *corev1.SpdmListAttestationResponse
		wantJSON string
		wantErr  string
	}{
		{name: "empty page", reply: &corev1.SpdmListAttestationResponse{}, wantJSON: `{"jobs":[],"nextPageToken":""}`},
		{name: "omitted status is in progress", reply: &corev1.SpdmListAttestationResponse{
			Statuses:      []*corev1.SpdmAttestationJobStatus{{JobId: &corev1.UUID{Value: testAttestationJobID}, MachineIds: []*corev1.MachineId{{Id: "m1"}}}},
			NextPageToken: "next",
		}, wantJSON: `{"jobs":[{"jobId":"` + testAttestationJobID + `","machineIds":["m1"],"attestationStatus":"InProgress"}],"nextPageToken":"next"}`},
		{name: "missing job ID", reply: &corev1.SpdmListAttestationResponse{Statuses: []*corev1.SpdmAttestationJobStatus{{}}}, wantErr: "job ID"},
		{name: "unknown status", reply: &corev1.SpdmListAttestationResponse{Statuses: []*corev1.SpdmAttestationJobStatus{{JobId: &corev1.UUID{Value: testAttestationJobID}, AttestationStatus: 9}}}, wantErr: "unknown attestation status"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var got APIAttestationJobList
			err := got.FromProto(tc.reply)
			if tc.wantErr != "" {
				require.Error(t, err)
				assert.Contains(t, err.Error(), tc.wantErr)
				return
			}
			require.NoError(t, err)
			body, err := json.Marshal(got)
			require.NoError(t, err)
			assert.JSONEq(t, tc.wantJSON, string(body))
		})
	}
}

func TestAttestationDevicePhase_FromCoreState(t *testing.T) {
	cases := []struct {
		state string
		want  AttestationDevicePhase
	}{
		{state: "FetchMetadata", want: AttestationDevicePhaseFetchMetadata},
		{state: `PollEvidenceCollection { task_id: "secret-task", retry_count: 1 }`, want: AttestationDevicePhasePollEvidenceCollection},
		{state: `Failed("verifier said no")`, want: AttestationDevicePhaseFailed},
		{state: "Waived", want: AttestationDevicePhaseWaived},
		{state: "Cancelled", want: AttestationDevicePhaseUnknown},
		{state: "", want: AttestationDevicePhaseUnknown},
		{state: "failed", want: AttestationDevicePhaseUnknown},
	}
	for _, tc := range cases {
		t.Run(tc.state, func(t *testing.T) {
			var got AttestationDevicePhase
			got.FromCoreState(tc.state)
			assert.Equal(t, tc.want, got)
		})
	}
}

func TestAPIAttestationJob_FromProto(t *testing.T) {
	started := time.Date(2026, 11, 20, 10, 0, 0, 0, time.UTC)
	waive := corev1.SpdmCancellationTarget_SPDM_CANCELLATION_TARGET_WAIVE
	unknownTarget := corev1.SpdmCancellationTarget(7)
	device := func() *corev1.SpdmAttestationDetails {
		return &corev1.SpdmAttestationDetails{
			MachineId: &corev1.MachineId{Id: "m1"},
			DeviceId:  "VERA_CPU_0",
			State:     `Failed("evidence mismatch at 0xdead")`,
			StartedAt: timestamppb.New(started),
		}
	}
	cases := []struct {
		name     string
		reply    *corev1.SpdmGetAttestationResponse
		wantJSON string
		wantErr  string
	}{
		{name: "device without failure text", reply: &corev1.SpdmGetAttestationResponse{AttestationsDetails: []*corev1.SpdmAttestationDetails{device()}},
			wantJSON: `{"jobId":"` + testAttestationJobID + `","devices":[{"machineId":"m1","deviceId":"VERA_CPU_0","phase":"Failed","startedAt":"2026-11-20T10:00:00Z",
				"completedAt":null,"cancellationRequestedAt":null,"cancellationTarget":null}]}`},
		{name: "cancellation request", reply: &corev1.SpdmGetAttestationResponse{AttestationsDetails: []*corev1.SpdmAttestationDetails{func() *corev1.SpdmAttestationDetails {
			d := device()
			d.State = "Waived"
			d.CompletedAt = timestamppb.New(started.Add(time.Minute))
			d.CancelledAt = timestamppb.New(started.Add(30 * time.Second))
			d.CancellationTarget = &waive
			return d
		}()}},
			wantJSON: `{"jobId":"` + testAttestationJobID + `","devices":[{"machineId":"m1","deviceId":"VERA_CPU_0","phase":"Waived","startedAt":"2026-11-20T10:00:00Z",
				"completedAt":"2026-11-20T10:01:00Z","cancellationRequestedAt":"2026-11-20T10:00:30Z","cancellationTarget":"Waive"}]}`},
		{name: "empty reply", reply: &corev1.SpdmGetAttestationResponse{}, wantErr: "no devices"},
		{name: "nil reply", reply: nil, wantErr: "no devices"},
		{name: "missing device ID", reply: &corev1.SpdmGetAttestationResponse{AttestationsDetails: []*corev1.SpdmAttestationDetails{func() *corev1.SpdmAttestationDetails {
			d := device()
			d.DeviceId = ""
			return d
		}()}}, wantErr: "device ID"},
		{name: "missing start", reply: &corev1.SpdmGetAttestationResponse{AttestationsDetails: []*corev1.SpdmAttestationDetails{func() *corev1.SpdmAttestationDetails {
			d := device()
			d.StartedAt = nil
			return d
		}()}}, wantErr: "start time"},
		{name: "unknown target", reply: &corev1.SpdmGetAttestationResponse{AttestationsDetails: []*corev1.SpdmAttestationDetails{func() *corev1.SpdmAttestationDetails {
			d := device()
			d.CancellationTarget = &unknownTarget
			return d
		}()}}, wantErr: "cancellation target"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var got APIAttestationJob
			err := got.FromProto(testAttestationJobID, tc.reply)
			if tc.wantErr != "" {
				require.Error(t, err)
				assert.Contains(t, err.Error(), tc.wantErr)
				assert.Equal(t, APIAttestationJob{}, got)
				return
			}
			require.NoError(t, err)
			body, err := json.Marshal(got)
			require.NoError(t, err)
			assert.JSONEq(t, tc.wantJSON, string(body))
			assert.NotContains(t, string(body), "0xdead")
		})
	}
}

func TestAPIAttestationJobActionRequest_Validate(t *testing.T) {
	cases := []struct {
		name    string
		req     APIAttestationJobActionRequest
		wantErr string
	}{
		{name: "waive", req: APIAttestationJobActionRequest{SiteID: testAttestationSiteID, JobID: testAttestationJobID, Action: AttestationCancellationTargetWaive}},
		{name: "fail", req: APIAttestationJobActionRequest{SiteID: testAttestationSiteID, JobID: testAttestationJobID, Action: AttestationCancellationTargetFail}},
		{name: "missing action", req: APIAttestationJobActionRequest{SiteID: testAttestationSiteID, JobID: testAttestationJobID}, wantErr: "action"},
		{name: "unknown action", req: APIAttestationJobActionRequest{SiteID: testAttestationSiteID, JobID: testAttestationJobID, Action: "waive"}, wantErr: "action"},
		{name: "invalid job ID", req: APIAttestationJobActionRequest{SiteID: testAttestationSiteID, JobID: "1", Action: AttestationCancellationTargetWaive}, wantErr: "jobId"},
		{name: "missing site", req: APIAttestationJobActionRequest{JobID: testAttestationJobID, Action: AttestationCancellationTargetWaive}, wantErr: "siteId"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			err := tc.req.Validate()
			if tc.wantErr == "" {
				require.NoError(t, err)
				assert.Equal(t, testAttestationJobID, tc.req.ToProto().GetValue())
				return
			}
			require.Error(t, err)
			assert.Contains(t, err.Error(), tc.wantErr)
		})
	}
}

const testAttestationMachineID = "fm100htjtiaehv1n5vh67tbmqq4eabcjdmabc2sbrhuqcmo7gjmxgqfbab0"

func TestAPIMachineAttestationTrigger_OpenAPISchema(t *testing.T) {
	schema := testRackPowerSchema(t, "MachineAttestationTrigger")
	machine := `"machineId":"` + testAttestationMachineID + `","resolvedHardwareClass":"nvidia_gb200"`
	job := `"jobId":"0d5e9a7c-3b1f-4e62-9a8d-c47f2b6e1a95","startedAt":"2026-11-20T18:05:40Z","devicesUnderAttestation":2,"attesterIds":["HGX_IRoT_GPU_0","HGX_IRoT_GPU_1"]`
	idle := `"jobId":null,"startedAt":null,"devicesUnderAttestation":0,"attesterIds":[]`
	cases := []struct {
		name  string
		body  string
		valid bool
	}{
		{name: "scheduled", valid: true, body: `{` + machine + `,"outcome":"Scheduled","usedAnyFallback":false,"profileVersion":"V1-T1763661852000000",` + job + `}`},
		{name: "partially satisfied", valid: true, body: `{` + machine + `,"outcome":"PartiallySatisfied","usedAnyFallback":true,"profileVersion":"V1",` + job + `}`},
		{name: "disabled", valid: true, body: `{` + machine + `,"outcome":"AttestationDisabled","usedAnyFallback":false,"profileVersion":"V1",` + idle + `}`},
		{name: "no profile", valid: true, body: `{` + machine + `,"outcome":"NoProfile","usedAnyFallback":false,"profileVersion":null,` + idle + `}`},
		{name: "class not recorded", valid: true, body: `{` + machine + `,"outcome":"ClassNotRecorded","usedAnyFallback":false,"profileVersion":null,` + idle + `}`},
		{name: "scheduled without a job", body: `{` + machine + `,"outcome":"Scheduled","usedAnyFallback":false,"profileVersion":"V1","jobId":null,"startedAt":"2026-11-20T18:05:40Z","devicesUnderAttestation":1,"attesterIds":["HGX_IRoT_GPU_0"]}`},
		{name: "scheduled with no attesters", body: `{` + machine + `,"outcome":"Scheduled","usedAnyFallback":false,"profileVersion":"V1","jobId":"0d5e9a7c-3b1f-4e62-9a8d-c47f2b6e1a95","startedAt":"2026-11-20T18:05:40Z","devicesUnderAttestation":1,"attesterIds":[]}`},
		{name: "no profile with a version", body: `{` + machine + `,"outcome":"NoProfile","usedAnyFallback":false,"profileVersion":"V1",` + idle + `}`},
		{name: "no profile using the fallback", body: `{` + machine + `,"outcome":"NoProfile","usedAnyFallback":true,"profileVersion":null,` + idle + `}`},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var doc any
			require.NoError(t, json.Unmarshal([]byte(tc.body), &doc))
			if tc.valid {
				assert.NoError(t, schema.Validate(doc))
				return
			}
			assert.Error(t, schema.Validate(doc))
		})
	}
}

func TestAPIMachineAttestationTriggerRequest_Validate(t *testing.T) {
	cases := []struct {
		name    string
		req     APIMachineAttestationTriggerRequest
		wantErr string
	}{
		{name: "valid", req: APIMachineAttestationTriggerRequest{MachineID: testAttestationMachineID, RedfishTimeoutSecs: cutil.GetPtr(uint32(10))}},
		{name: "printable synthetic ID", req: APIMachineAttestationTriggerRequest{MachineID: "a b%~", RedfishTimeoutSecs: cutil.GetPtr(uint32(1))}},
		{name: "empty ID", req: APIMachineAttestationTriggerRequest{RedfishTimeoutSecs: cutil.GetPtr(uint32(1))}, wantErr: "machineId"},
		{name: "control character", req: APIMachineAttestationTriggerRequest{MachineID: "a\tb", RedfishTimeoutSecs: cutil.GetPtr(uint32(1))}, wantErr: "machineId"},
		{name: "non-ASCII", req: APIMachineAttestationTriggerRequest{MachineID: "é", RedfishTimeoutSecs: cutil.GetPtr(uint32(1))}, wantErr: "machineId"},
		{name: "invalid UTF-8", req: APIMachineAttestationTriggerRequest{MachineID: "\xff", RedfishTimeoutSecs: cutil.GetPtr(uint32(1))}, wantErr: "machineId"},
		{name: "missing timeout", req: APIMachineAttestationTriggerRequest{MachineID: testAttestationMachineID}, wantErr: "redfishTimeoutSecs"},
		{name: "zero timeout", req: APIMachineAttestationTriggerRequest{MachineID: testAttestationMachineID, RedfishTimeoutSecs: cutil.GetPtr(uint32(0))}, wantErr: "redfishTimeoutSecs"},
		{name: "timeout above cap", req: APIMachineAttestationTriggerRequest{MachineID: testAttestationMachineID, RedfishTimeoutSecs: cutil.GetPtr(uint32(11))}, wantErr: "redfishTimeoutSecs"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			err := tc.req.Validate()
			if tc.wantErr == "" {
				require.NoError(t, err)
				p := tc.req.ToProto()
				assert.Equal(t, tc.req.MachineID, p.GetMachineId().GetId())
				assert.Equal(t, *tc.req.RedfishTimeoutSecs, p.GetRedfishTimeoutSecs())
				assert.Nil(t, p.AttesterIdRegex)
				return
			}
			require.Error(t, err)
			assert.Contains(t, err.Error(), tc.wantErr)
		})
	}
}

func TestAPIMachineAttestationTrigger_FromProto(t *testing.T) {
	started := time.Date(2026, 11, 20, 10, 0, 0, 123000, time.UTC)
	jobID := "4f0c6f0e-7f1d-4a43-9a52-6a1f6f4c0b11"
	scheduled := func() *corev1.SpdmMachineAttestationTriggerResponse {
		return &corev1.SpdmMachineAttestationTriggerResponse{
			MachineId:               &corev1.MachineId{Id: testAttestationMachineID},
			DevicesUnderAttestation: 2,
			ResolvedHardwareClass:   "nvidia_gb200",
			Outcome:                 corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_SCHEDULED,
			ProfileVersion:          cutil.GetPtr("V1-T1"),
			StartedAt:               timestamppb.New(started),
			JobId:                   &corev1.UUID{Value: jobID},
			AttesterIds:             []string{"A", "B"},
		}
	}
	noWork := func(outcome corev1.SpdmSchedulingOutcome, version *string) *corev1.SpdmMachineAttestationTriggerResponse {
		return &corev1.SpdmMachineAttestationTriggerResponse{
			MachineId: &corev1.MachineId{Id: testAttestationMachineID}, Outcome: outcome, ProfileVersion: version,
		}
	}
	cases := []struct {
		name     string
		reply    *corev1.SpdmMachineAttestationTriggerResponse
		wantJSON string
		wantErr  string
	}{
		{
			name:  "scheduled",
			reply: scheduled(),
			wantJSON: `{"machineId":"` + testAttestationMachineID + `","outcome":"Scheduled","resolvedHardwareClass":"nvidia_gb200","usedAnyFallback":false,
				"profileVersion":"V1-T1","devicesUnderAttestation":2,"jobId":"` + jobID + `","startedAt":"2026-11-20T10:00:00.000123Z","attesterIds":["A","B"]}`,
		},
		{
			name:  "disabled by a None profile carries its version",
			reply: noWork(corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_ATTESTATION_DISABLED, cutil.GetPtr("V3-T1")),
			wantJSON: `{"machineId":"` + testAttestationMachineID + `","outcome":"AttestationDisabled","resolvedHardwareClass":"","usedAnyFallback":false,
				"profileVersion":"V3-T1","devicesUnderAttestation":0,"jobId":null,"startedAt":null,"attesterIds":[]}`,
		},
		{
			name:  "no profile",
			reply: noWork(corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_NO_PROFILE, nil),
			wantJSON: `{"machineId":"` + testAttestationMachineID + `","outcome":"NoProfile","resolvedHardwareClass":"","usedAnyFallback":false,
				"profileVersion":null,"devicesUnderAttestation":0,"jobId":null,"startedAt":null,"attesterIds":[]}`,
		},
		{name: "other machine", reply: func() *corev1.SpdmMachineAttestationTriggerResponse {
			r := scheduled()
			r.MachineId.Id = "other"
			return r
		}(), wantErr: "different machine"},
		{name: "unspecified outcome", reply: noWork(0, nil), wantErr: "unsupported outcome"},
		{name: "attester override outcome", reply: noWork(corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_ATTESTER_OVERRIDE_SCHEDULED, nil), wantErr: "unsupported outcome"},
		{name: "regex echoed", reply: func() *corev1.SpdmMachineAttestationTriggerResponse {
			r := scheduled()
			r.AttesterIdRegex = cutil.GetPtr("")
			return r
		}(), wantErr: "override"},
		{name: "scheduled without version", reply: func() *corev1.SpdmMachineAttestationTriggerResponse {
			r := scheduled()
			r.ProfileVersion = nil
			return r
		}(), wantErr: "profile version"},
		{name: "no profile with version", reply: noWork(corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_NO_PROFILE, cutil.GetPtr("V1")), wantErr: "deciding profile"},
		{name: "no work with a job", reply: func() *corev1.SpdmMachineAttestationTriggerResponse {
			r := noWork(corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_NO_ATTESTERS_FOUND, cutil.GetPtr("V1"))
			r.JobId = &corev1.UUID{Value: jobID}
			return r
		}(), wantErr: "scheduled work"},
		{name: "count disagrees with attesters", reply: func() *corev1.SpdmMachineAttestationTriggerResponse {
			r := scheduled()
			r.DevicesUnderAttestation = 3
			return r
		}(), wantErr: "device count"},
		{name: "unsorted attesters", reply: func() *corev1.SpdmMachineAttestationTriggerResponse {
			r := scheduled()
			r.AttesterIds = []string{"B", "A"}
			return r
		}(), wantErr: "sorted"},
		{name: "missing start", reply: func() *corev1.SpdmMachineAttestationTriggerResponse {
			r := scheduled()
			r.StartedAt = nil
			return r
		}(), wantErr: "start time"},
		{name: "nil job UUID", reply: func() *corev1.SpdmMachineAttestationTriggerResponse {
			r := scheduled()
			r.JobId = &corev1.UUID{Value: "00000000-0000-0000-0000-000000000000"}
			return r
		}(), wantErr: "job ID"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var got APIMachineAttestationTrigger
			err := got.FromProto(testAttestationMachineID, tc.reply)
			if tc.wantErr != "" {
				require.Error(t, err)
				assert.Contains(t, err.Error(), tc.wantErr)
				assert.Equal(t, APIMachineAttestationTrigger{}, got)
				return
			}
			require.NoError(t, err)
			body, err := json.Marshal(got)
			require.NoError(t, err)
			assert.JSONEq(t, tc.wantJSON, string(body))
		})
	}
}

func TestAPIMachineAttestationStatusRequest_Validate(t *testing.T) {
	cases := []struct {
		name    string
		req     APIMachineAttestationStatusRequest
		wantErr string
	}{
		{name: "default timeout", req: APIMachineAttestationStatusRequest{MachineID: testAttestationMachineID}},
		{name: "maximum timeout", req: APIMachineAttestationStatusRequest{MachineID: testAttestationMachineID, RedfishTimeoutSecs: cutil.GetPtr(uint32(35))}},
		{name: "zero timeout", req: APIMachineAttestationStatusRequest{MachineID: testAttestationMachineID, RedfishTimeoutSecs: cutil.GetPtr(uint32(0))}, wantErr: "redfishTimeoutSecs"},
		{name: "timeout above cap", req: APIMachineAttestationStatusRequest{MachineID: testAttestationMachineID, RedfishTimeoutSecs: cutil.GetPtr(uint32(36))}, wantErr: "redfishTimeoutSecs"},
		{name: "empty ID", req: APIMachineAttestationStatusRequest{}, wantErr: "machineId"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			err := tc.req.Validate()
			if tc.wantErr == "" {
				require.NoError(t, err)
				machine := tc.req.ToProto().GetMachine()
				require.NotNil(t, machine)
				assert.Equal(t, tc.req.MachineID, machine.GetMachineId().GetId())
				assert.Equal(t, tc.req.RedfishTimeoutSecs, machine.RedfishTimeoutSecs)
				return
			}
			require.Error(t, err)
			assert.Contains(t, err.Error(), tc.wantErr)
		})
	}
}

func TestAPIMachineAttestationStatus_FromProto(t *testing.T) {
	passed := corev1.SpdmAttestationStatus_SPDM_ATT_PASSED
	selected := corev1.SpdmAttesterSelectionStatus_SPDM_ATTESTER_SELECTION_STATUS_SELECTED
	noProfile := corev1.SpdmAttesterSelectionStatus_SPDM_ATTESTER_SELECTION_STATUS_NO_PROFILE
	unknown := corev1.SpdmAttesterSelectionStatus(42)
	row := func(status *corev1.SpdmAttestationStatus, selection *corev1.SpdmAttesterSelectionStatus) *corev1.SpdmMachineAttestationStatus {
		return &corev1.SpdmMachineAttestationStatus{MachineId: &corev1.MachineId{Id: testAttestationMachineID}, AttestationStatus: status, AttesterSelectionStatus: selection}
	}
	cases := []struct {
		name     string
		reply    *corev1.ListMachineAttestationStatusesResponse
		wantJSON string
		wantErr  string
	}{
		{name: "passed", reply: &corev1.ListMachineAttestationStatusesResponse{Statuses: []*corev1.SpdmMachineAttestationStatus{row(&passed, &selected)}},
			wantJSON: `{"machineId":"` + testAttestationMachineID + `","attestationStatus":"Passed","attesterSelectionStatus":"Selected"}`},
		{name: "empty selection has null status", reply: &corev1.ListMachineAttestationStatusesResponse{Statuses: []*corev1.SpdmMachineAttestationStatus{row(nil, &noProfile)}},
			wantJSON: `{"machineId":"` + testAttestationMachineID + `","attestationStatus":null,"attesterSelectionStatus":"NoProfile"}`},
		{name: "no rows", reply: &corev1.ListMachineAttestationStatusesResponse{}, wantErr: "exactly one"},
		{name: "continuation", reply: &corev1.ListMachineAttestationStatusesResponse{Statuses: []*corev1.SpdmMachineAttestationStatus{row(&passed, &selected)}, NextPageToken: "x"}, wantErr: "exactly one"},
		{name: "missing selection", reply: &corev1.ListMachineAttestationStatusesResponse{Statuses: []*corev1.SpdmMachineAttestationStatus{row(&passed, nil)}}, wantErr: "selection"},
		{name: "unknown selection", reply: &corev1.ListMachineAttestationStatusesResponse{Statuses: []*corev1.SpdmMachineAttestationStatus{row(&passed, &unknown)}}, wantErr: "selection"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var got APIMachineAttestationStatus
			err := got.FromProto(testAttestationMachineID, tc.reply)
			if tc.wantErr != "" {
				require.Error(t, err)
				assert.Contains(t, err.Error(), tc.wantErr)
				return
			}
			require.NoError(t, err)
			body, err := json.Marshal(got)
			require.NoError(t, err)
			assert.JSONEq(t, tc.wantJSON, string(body))
		})
	}
}

func TestAPIAttestationFleetRequest_ToProto(t *testing.T) {
	failed := AttestationStatusFailed
	passed := AttestationStatusPassed
	dpu := AttestationMachineTypeDpu
	cases := []struct {
		name        string
		req         APIAttestationFleetRequest
		wantErr     string
		wantStatus  *corev1.SpdmAttestationStatus
		wantType    *corev1.MachineType
		wantSize    uint32
		wantToken   string
		statusIsSet bool
	}{
		{name: "defaults", req: APIAttestationFleetRequest{SiteID: testAttestationSiteID}},
		{name: "filters and cursor", req: APIAttestationFleetRequest{SiteID: testAttestationSiteID, Status: &failed, MachineType: &dpu, PageSize: cutil.GetPtr(uint32(5)), PageToken: "tok", OrderBy: cutil.GetPtr(AttestationStatusOrderByMachineIDAsc)},
			wantStatus: cutil.GetPtr(corev1.SpdmAttestationStatus_SPDM_ATT_FAILED), wantType: cutil.GetPtr(corev1.MachineType_DPU), wantSize: 5, wantToken: "tok"},
		{name: "passed keeps its own number", req: APIAttestationFleetRequest{SiteID: testAttestationSiteID, Status: &passed},
			wantStatus: cutil.GetPtr(corev1.SpdmAttestationStatus_SPDM_ATT_PASSED)},
		{name: "empty status", req: APIAttestationFleetRequest{SiteID: testAttestationSiteID, Status: (*AttestationStatus)(cutil.GetPtr(""))}, wantErr: "status"},
		{name: "unknown machine type", req: APIAttestationFleetRequest{SiteID: testAttestationSiteID, MachineType: (*AttestationMachineType)(cutil.GetPtr("PowerShelf"))}, wantErr: "machineType"},
		{name: "empty machine type", req: APIAttestationFleetRequest{SiteID: testAttestationSiteID, MachineType: (*AttestationMachineType)(cutil.GetPtr(""))}, wantErr: "machineType"},
		{name: "zero page size", req: APIAttestationFleetRequest{SiteID: testAttestationSiteID, PageSize: cutil.GetPtr(uint32(0))}, wantErr: "pageSize"},
		{name: "page size above cap", req: APIAttestationFleetRequest{SiteID: testAttestationSiteID, PageSize: cutil.GetPtr(uint32(101))}, wantErr: "pageSize"},
		{name: "other order", req: APIAttestationFleetRequest{SiteID: testAttestationSiteID, OrderBy: cutil.GetPtr("MACHINE_ID_DESC")}, wantErr: "orderBy"},
		{name: "empty order", req: APIAttestationFleetRequest{SiteID: testAttestationSiteID, OrderBy: cutil.GetPtr("")}, wantErr: "orderBy"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			err := tc.req.Validate()
			if tc.wantErr != "" {
				require.Error(t, err)
				assert.Contains(t, err.Error(), tc.wantErr)
				return
			}
			require.NoError(t, err)
			fleet := tc.req.ToProto().GetFleet()
			require.NotNil(t, fleet)
			assert.Equal(t, tc.wantStatus, fleet.AttestationStatus)
			assert.Equal(t, tc.wantType, fleet.MachineType)
			assert.Equal(t, tc.wantSize, fleet.GetPageSize())
			assert.Equal(t, tc.wantToken, fleet.GetPageToken())
		})
	}
}

func TestAPIAttestationFleetPage_FromProto(t *testing.T) {
	inProgress := corev1.SpdmAttestationStatus_SPDM_ATT_IN_PROGRESS
	selected := corev1.SpdmAttesterSelectionStatus_SPDM_ATTESTER_SELECTION_STATUS_SELECTED
	cases := []struct {
		name     string
		reply    *corev1.ListMachineAttestationStatusesResponse
		wantJSON string
		wantErr  string
	}{
		{name: "empty page", reply: &corev1.ListMachineAttestationStatusesResponse{}, wantJSON: `{"statuses":[],"nextPageToken":""}`},
		{name: "present zero is InProgress and absent is null", reply: &corev1.ListMachineAttestationStatusesResponse{
			Statuses: []*corev1.SpdmMachineAttestationStatus{
				{MachineId: &corev1.MachineId{Id: "m1"}, AttestationStatus: &inProgress},
				{MachineId: &corev1.MachineId{Id: "m2"}},
			},
			NextPageToken: "next",
		}, wantJSON: `{"statuses":[
			{"machineId":"m1","attestationStatus":"InProgress","attesterSelectionStatus":null},
			{"machineId":"m2","attestationStatus":null,"attesterSelectionStatus":null}],"nextPageToken":"next"}`},
		{name: "live selection on a fleet row", reply: &corev1.ListMachineAttestationStatusesResponse{
			Statuses: []*corev1.SpdmMachineAttestationStatus{{MachineId: &corev1.MachineId{Id: "m1"}, AttesterSelectionStatus: &selected}},
		}, wantErr: "live selection"},
		{name: "unknown status", reply: &corev1.ListMachineAttestationStatusesResponse{
			Statuses: []*corev1.SpdmMachineAttestationStatus{{MachineId: &corev1.MachineId{Id: "m1"}, AttestationStatus: (*corev1.SpdmAttestationStatus)(cutil.GetPtr(int32(7)))}},
		}, wantErr: "unknown attestation status"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var got APIAttestationFleetPage
			err := got.FromProto(tc.reply)
			if tc.wantErr != "" {
				require.Error(t, err)
				assert.Contains(t, err.Error(), tc.wantErr)
				return
			}
			require.NoError(t, err)
			body, err := json.Marshal(got)
			require.NoError(t, err)
			assert.JSONEq(t, tc.wantJSON, string(body))
		})
	}
}
