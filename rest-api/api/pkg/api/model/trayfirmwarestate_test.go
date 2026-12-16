// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"
	"time"

	"github.com/santhosh-tekuri/jsonschema/v6"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/types/known/timestamppb"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	flowv1 "github.com/NVIDIA/infra-controller/rest-api/proto/flow/gen/v1"
	"github.com/NVIDIA/infra-controller/rest-api/sdk/standard"
)

// TestAPIFirmwareObservation_FromProto protects partial inventory and absent
// evidence so REST and SDK clients cannot mistake failed reads for empty inventory.
func TestAPIFirmwareObservation_FromProto(t *testing.T) {
	cases := []struct {
		name  string
		input *flowv1.FirmwareActualDetails
		want  string
	}{
		{
			// Repeated names/lookup IDs are valid; a failed peer must stay in place.
			name: "partial inventory retains identities duplicates and missing metadata",
			input: testFirmwareActual(&corev1.ComponentFirmwareInstalled{
				Source:     cutil.GetPtr(corev1.ComponentFirmwareSource_COMPONENT_FIRMWARE_SOURCE_REDFISH),
				ObservedAt: timestamppb.New(time.Date(2026, 11, 30, 18, 0, 2, 0, time.UTC)),
				Result: &corev1.ComponentFirmwareInstalled_Inventory{Inventory: &corev1.ComponentFirmwareInventory{Entries: []*corev1.ComponentFirmwareInventoryEntry{
					{
						InventoryId: cutil.GetPtr("lookup"),
						Result:      &corev1.ComponentFirmwareInventoryEntry_Component{Component: &corev1.ComponentFirmwareInstalledComponent{Id: cutil.GetPtr("reported"), Name: cutil.GetPtr("Vendor Controller"), Version: cutil.GetPtr("24.10.01-vendor")}},
					},
					{
						InventoryId: cutil.GetPtr("failed"),
						Result:      &corev1.ComponentFirmwareInventoryEntry_Error{Error: &corev1.ComponentFirmwareError{Code: corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_READ_FAILED, Message: "secret https://user:pass@manifest"}},
					},
					{
						InventoryId: cutil.GetPtr("lookup"),
						Result:      &corev1.ComponentFirmwareInventoryEntry_Component{Component: &corev1.ComponentFirmwareInstalledComponent{Name: cutil.GetPtr("Vendor Controller"), Version: cutil.GetPtr("")}},
					},
					{Result: &corev1.ComponentFirmwareInventoryEntry_Component{Component: &corev1.ComponentFirmwareInstalledComponent{Id: cutil.GetPtr("reported-only")}}},
					// Explicit empty identity/name must remain distinct from the absent peer above.
					{
						InventoryId: cutil.GetPtr(""),
						Result:      &corev1.ComponentFirmwareInventoryEntry_Component{Component: &corev1.ComponentFirmwareInstalledComponent{Id: cutil.GetPtr(""), Name: cutil.GetPtr("")}},
					},
					{InventoryId: cutil.GetPtr("unsupported")},
				}}},
			}),
			want: `{"source":"Redfish","observed":"2026-11-30T18:00:02Z","entries":[
				{"inventoryId":"lookup","component":{"id":"reported","name":"Vendor Controller","version":"24.10.01-vendor"},"error":null},
				{"inventoryId":"failed","component":null,"error":"ReadFailed"},
				{"inventoryId":"lookup","component":{"id":null,"name":"Vendor Controller","version":""},"error":null},
				{"inventoryId":null,"component":{"id":"reported-only","name":null,"version":null},"error":null},
				{"inventoryId":"","component":{"id":"","name":"","version":null},"error":null},
				{"inventoryId":"unsupported","component":null,"error":"Unsupported"}],"error":null}`,
		},
		{
			// A bad receipt must not hide an otherwise successful collection.
			name: "empty inventory with invalid timestamp",
			input: testFirmwareActual(&corev1.ComponentFirmwareInstalled{
				Source: cutil.GetPtr(corev1.ComponentFirmwareSource_COMPONENT_FIRMWARE_SOURCE_RMS), ObservedAt: &timestamppb.Timestamp{Nanos: 1_000_000_000},
				Result: &corev1.ComponentFirmwareInstalled_Inventory{Inventory: &corev1.ComponentFirmwareInventory{}},
			}),
			want: `{"source":"RMS","observed":null,"entries":[],"error":null}`,
		},
		{
			// An unknown source must not erase a valid receipt, including for empty inventory.
			name: "empty inventory with unrecognized source retains receipt",
			input: testFirmwareActual(&corev1.ComponentFirmwareInstalled{
				Source:     cutil.GetPtr(corev1.ComponentFirmwareSource(99)),
				ObservedAt: timestamppb.New(time.Date(2026, 11, 30, 18, 0, 2, 0, time.UTC)),
				Result:     &corev1.ComponentFirmwareInstalled_Inventory{Inventory: &corev1.ComponentFirmwareInventory{}},
			}),
			want: `{"source":null,"observed":"2026-11-30T18:00:02Z","entries":[],"error":null}`,
		},
		{
			// A configuration source cannot identify the reader of installed firmware.
			name: "expectation source is not an observation source",
			input: testFirmwareActual(&corev1.ComponentFirmwareInstalled{
				Source: cutil.GetPtr(corev1.ComponentFirmwareSource_COMPONENT_FIRMWARE_SOURCE_EFFECTIVE_HOST_CONFIGURATION),
				Result: &corev1.ComponentFirmwareInstalled_Inventory{Inventory: &corev1.ComponentFirmwareInventory{}},
			}),
			want: `{"source":null,"observed":null,"entries":[],"error":null}`,
		},
		{
			// Backend selection survives failure; a supplied timestamp cannot imply a collection.
			name: "collection error retains source but not receipt time",
			input: testFirmwareActual(&corev1.ComponentFirmwareInstalled{
				Source: cutil.GetPtr(corev1.ComponentFirmwareSource_COMPONENT_FIRMWARE_SOURCE_RMS), ObservedAt: timestamppb.Now(),
				Result: &corev1.ComponentFirmwareInstalled_Error{Error: &corev1.ComponentFirmwareError{Code: corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_CREDENTIALS_UNAVAILABLE, Message: "secret"}},
			}),
			want: `{"source":"RMS","observed":null,"entries":[],"error":"CredentialsUnavailable"}`,
		},
		{
			// Flow can fail before Core is reached, leaving no reader identity.
			name: "Flow deadline", input: &flowv1.FirmwareActualDetails{Result: &flowv1.FirmwareActualDetails_Error{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_DEADLINE_EXCEEDED}},
			want: `{"source":null,"observed":null,"entries":[],"error":"DeadlineExceeded"}`,
		},
		{
			// Omitted sections from older providers are unavailable, not successful empty reads.
			name: "missing section", want: `{"source":null,"observed":null,"entries":[],"error":"Unsupported"}`,
		},
		{
			// An empty wire envelope has no evidence, even though the section is present.
			name: "empty Flow wrapper", input: &flowv1.FirmwareActualDetails{},
			want: `{"source":null,"observed":null,"entries":[],"error":"Unsupported"}`,
		},
		{
			// The wrapper alone cannot establish that Core returned inventory.
			name: "missing nested result", input: testFirmwareActual(&corev1.ComponentFirmwareInstalled{}),
			want: `{"source":null,"observed":null,"entries":[],"error":"Unsupported"}`,
		},
		{
			// Unknown error categories remain failures rather than leaking integer strings.
			name: "unrecognized Core error", input: testFirmwareActual(&corev1.ComponentFirmwareInstalled{Result: &corev1.ComponentFirmwareInstalled_Error{Error: &corev1.ComponentFirmwareError{Code: 99}}}),
			want: `{"source":null,"observed":null,"entries":[],"error":"InvalidResponse"}`,
		},
	}
	schema := testComponentSchema(t, "FirmwareObservation")
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			// Distinct stale fields catch partial resets, including success after a failure.
			got := APIFirmwareObservation{
				Source:   cutil.GetPtr[APIFirmwareSource]("stale"),
				Observed: cutil.GetPtr(time.Date(2025, 1, 1, 0, 0, 0, 0, time.UTC)),
				Entries:  []APIFirmwareInventoryEntry{{InventoryID: cutil.GetPtr("stale")}},
				Error:    cutil.GetPtr[APIFirmwareReadError]("ReadFailed"),
			}

			got.FromProto(tc.input)

			assertFirmwareJSON[standard.FirmwareObservation](t, schema, got, tc.want)
		})
	}
}

// TestAPIExpectedFirmware_FromProto keeps effective defaults separate from
// logical comparisons and preserves unavailable evidence across REST and SDK JSON.
func TestAPIExpectedFirmware_FromProto(t *testing.T) {
	cases := []struct {
		name  string
		input *flowv1.FirmwareDesiredDetails
		want  string
	}{
		{
			// Host configuration has no collection time, even if a provider sends one.
			name: "effective host defaults use configuration types and drive models",
			input: testFirmwareDesired(&corev1.ComponentFirmwareExpected{
				Source: cutil.GetPtr(corev1.ComponentFirmwareSource_COMPONENT_FIRMWARE_SOURCE_EFFECTIVE_HOST_CONFIGURATION), ObservedAt: timestamppb.Now(),
				Result: &corev1.ComponentFirmwareExpected_Host{Host: &corev1.ComponentHostFirmwareExpectations{Vendor: "dell", Model: "PowerEdge R750", Entries: []*corev1.ComponentHostFirmwareExpectation{
					// Typed metadata supplies identity, even when the compatibility string disagrees.
					{Component: "bmc", Version: "24.10.01", ComponentRef: &corev1.HostFirmwareComponentRef{Type: corev1.HostFirmwareComponentType_HOST_FIRMWARE_COMPONENT_TYPE_BMC}},
					{Component: "bmc", Version: "1.2-long", ComponentRef: &corev1.HostFirmwareComponentRef{Type: corev1.HostFirmwareComponentType_HOST_FIRMWARE_COMPONENT_TYPE_DRIVE, DriveModel: cutil.GetPtr("Vendor Model")}},
					// Distinct drive models must not collapse into one entry by component type.
					{Component: "drive-Other Model", Version: "2.3", ComponentRef: &corev1.HostFirmwareComponentRef{Type: corev1.HostFirmwareComponentType_HOST_FIRMWARE_COMPONENT_TYPE_DRIVE, DriveModel: cutil.GetPtr("Other Model")}},
					// Cx8 shares the host configuration enum instead of becoming unavailable.
					{Component: "cx8", Version: "40.1", ComponentRef: &corev1.HostFirmwareComponentRef{Type: corev1.HostFirmwareComponentType_HOST_FIRMWARE_COMPONENT_TYPE_CX8}},
				}}},
			}),
			want: `{"observed":null,"host":{"vendor":"dell","model":"PowerEdge R750","entries":[{"type":"BMC","driveModel":null,"version":"24.10.01"},{"type":"Drive","driveModel":"Vendor Model","version":"1.2-long"},{"type":"Drive","driveModel":"Other Model","version":"2.3"},{"type":"Cx8","driveModel":null,"version":"40.1"}]},"comparisons":null,"error":null}`,
		},
		{
			// Old producers and newer component types retain version evidence without a guessed type.
			name: "unavailable component types preserve defaults",
			input: testFirmwareDesired(&corev1.ComponentFirmwareExpected{
				Result: &corev1.ComponentFirmwareExpected_Host{Host: &corev1.ComponentHostFirmwareExpectations{Vendor: "dell", Model: "PowerEdge R750", Entries: []*corev1.ComponentHostFirmwareExpectation{
					{Component: "drive-Legacy Model", Version: "1.0"},
					{Component: "bmc", Version: "2.0", ComponentRef: &corev1.HostFirmwareComponentRef{Type: 99}},
					// Core uses UNSPECIFIED when a configured component has no known typed identity.
					{Component: "unknown", Version: "3.0", ComponentRef: &corev1.HostFirmwareComponentRef{Type: corev1.HostFirmwareComponentType_HOST_FIRMWARE_COMPONENT_TYPE_UNSPECIFIED}},
				}}},
			}),
			want: `{"observed":null,"host":{"vendor":"dell","model":"PowerEdge R750","entries":[{"type":null,"driveModel":null,"version":"1.0"},{"type":null,"driveModel":null,"version":"2.0"},{"type":null,"driveModel":null,"version":"3.0"}]},"comparisons":null,"error":null}`,
		},
		{
			// A catalog match with no defaults is different from missing configuration.
			name: "empty matched host defaults", input: testFirmwareDesired(&corev1.ComponentFirmwareExpected{Result: &corev1.ComponentFirmwareExpected_Host{Host: &corev1.ComponentHostFirmwareExpectations{Vendor: "dell", Model: "PowerEdge R750"}}}),
			want: `{"observed":null,"host":{"vendor":"dell","model":"PowerEdge R750","entries":[]},"comparisons":null,"error":null}`,
		},
		{
			// Preserve RMS row order/duplicates, and distinguish absent from unrecognized classification.
			name: "logical comparisons retain missing values and unknown classifications",
			input: testFirmwareDesired(&corev1.ComponentFirmwareExpected{
				Source: cutil.GetPtr(corev1.ComponentFirmwareSource_COMPONENT_FIRMWARE_SOURCE_RMS), ObservedAt: timestamppb.New(time.Date(2026, 11, 30, 18, 0, 2, 0, time.UTC)),
				Result: &corev1.ComponentFirmwareExpected_Comparisons{Comparisons: &corev1.ComponentFirmwareComparisons{Entries: []*corev1.ComponentFirmwareComparison{
					// Reverse lexical order catches sorting; repeated full selectors catch deduplication.
					{
						Component: cutil.GetPtr("BMC"), SkuId: cutil.GetPtr("sku-1"), ProposedVersion: cutil.GetPtr("24.10.01"),
						Status: corev1.ComponentFirmwareComparisonStatus_COMPONENT_FIRMWARE_COMPARISON_STATUS_MISMATCHED,
					},
					{
						Component: cutil.GetPtr("BIOS"), SkuId: cutil.GetPtr(""),
						Status: corev1.ComponentFirmwareComparisonStatus_COMPONENT_FIRMWARE_COMPARISON_STATUS_UNRECOGNIZED, UnrecognizedStatus: cutil.GetPtr[int32](77),
					},
					// A recognized status discards stray diagnostic integers from the provider.
					{
						Component: cutil.GetPtr("BMC"), SkuId: cutil.GetPtr("sku-1"),
						Status: corev1.ComponentFirmwareComparisonStatus_COMPONENT_FIRMWARE_COMPARISON_STATUS_MATCHED, UnrecognizedStatus: cutil.GetPtr[int32](5),
					},
					// A provider can identify an unknown classification without supplying its integer.
					{Status: corev1.ComponentFirmwareComparisonStatus_COMPONENT_FIRMWARE_COMPARISON_STATUS_UNRECOGNIZED},
					// A newer Core classification still reports Unrecognized without exposing its raw integer.
					{Status: 99},
					{}, // Core's explicit zero value means no classification was supplied.
					// Missing inventory and an unverified comparison retain their distinct classifications.
					{Status: corev1.ComponentFirmwareComparisonStatus_COMPONENT_FIRMWARE_COMPARISON_STATUS_MISSING},
					{Status: corev1.ComponentFirmwareComparisonStatus_COMPONENT_FIRMWARE_COMPARISON_STATUS_UNVERIFIED},
				}}},
			}),
			want: `{"observed":"2026-11-30T18:00:02Z","host":null,"comparisons":[
				{"componentName":"BMC","proposedVersion":"24.10.01","sku":"sku-1","status":"Mismatched"},
				{"componentName":"BIOS","proposedVersion":null,"sku":"","status":"Unrecognized"},
				{"componentName":"BMC","proposedVersion":null,"sku":"sku-1","status":"Matched"},
				{"componentName":null,"proposedVersion":null,"sku":null,"status":"Unrecognized"},
				{"componentName":null,"proposedVersion":null,"sku":null,"status":"Unrecognized"},
				{"componentName":null,"proposedVersion":null,"sku":null,"status":"Unspecified"},
				{"componentName":null,"proposedVersion":null,"sku":null,"status":"Missing"},
				{"componentName":null,"proposedVersion":null,"sku":null,"status":"Unverified"}],"error":null}`,
		},
		{
			// A successful read still has a receipt when RMS returns no comparison rows.
			name: "empty comparison retains receipt", input: testFirmwareDesired(&corev1.ComponentFirmwareExpected{
				Source: cutil.GetPtr(corev1.ComponentFirmwareSource_COMPONENT_FIRMWARE_SOURCE_RMS), ObservedAt: timestamppb.New(time.Date(2026, 11, 30, 18, 0, 2, 0, time.UTC)),
				Result: &corev1.ComponentFirmwareExpected_Comparisons{Comparisons: &corev1.ComponentFirmwareComparisons{}},
			}),
			want: `{"observed":"2026-11-30T18:00:02Z","host":null,"comparisons":[],"error":null}`,
		},
		{
			// A missing manifest must not become an empty successful comparison or expose its URL.
			name: "manifest unavailable", input: testFirmwareDesired(&corev1.ComponentFirmwareExpected{ObservedAt: timestamppb.Now(), Source: cutil.GetPtr(corev1.ComponentFirmwareSource_COMPONENT_FIRMWARE_SOURCE_RMS), Result: &corev1.ComponentFirmwareExpected_Error{Error: &corev1.ComponentFirmwareError{Code: corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_MANIFEST_UNAVAILABLE, Message: "https://user:secret@manifest"}}}),
			want: `{"observed":null,"host":null,"comparisons":null,"error":"ManifestUnavailable"}`,
		},
		{
			// A known dependency failure keeps its category on the independent desired path.
			name: "Flow not configured", input: &flowv1.FirmwareDesiredDetails{Result: &flowv1.FirmwareDesiredDetails_Error{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_NOT_CONFIGURED}},
			want: `{"observed":null,"host":null,"comparisons":null,"error":"NotConfigured"}`,
		},
		{
			// Unknown Flow failures stay categorized even before Core was contacted.
			name: "unrecognized Flow error", input: &flowv1.FirmwareDesiredDetails{Result: &flowv1.FirmwareDesiredDetails_Error{Error: 99}},
			want: `{"observed":null,"host":null,"comparisons":null,"error":"InvalidResponse"}`,
		},
		{
			// An omitted expectation section stays unavailable and clears prior evidence.
			name: "missing section", want: `{"observed":null,"host":null,"comparisons":null,"error":"Unsupported"}`,
		},
		{
			// An empty wire envelope has no evidence, even though the section is present.
			name: "empty Flow wrapper", input: &flowv1.FirmwareDesiredDetails{},
			want: `{"observed":null,"host":null,"comparisons":null,"error":"Unsupported"}`,
		},
		{
			// A present Core wrapper without its result is still unsupported evidence.
			name: "missing nested result", input: testFirmwareDesired(&corev1.ComponentFirmwareExpected{}),
			want: `{"observed":null,"host":null,"comparisons":null,"error":"Unsupported"}`,
		},
	}
	schema := testComponentSchema(t, "ExpectedFirmware")
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			// Seed both alternatives and their scalars so any partial reset is visible.
			got := APIExpectedFirmware{
				Observed:    cutil.GetPtr(time.Date(2025, 1, 1, 0, 0, 0, 0, time.UTC)),
				Host:        &APIExpectedHostFirmware{Vendor: "stale"},
				Comparisons: []APIFirmwareComparison{{Status: "Matched"}},
				Error:       cutil.GetPtr[APIFirmwareReadError]("ReadFailed"),
			}

			got.FromProto(tc.input)

			assertFirmwareJSON[standard.ExpectedFirmware](t, schema, got, tc.want)
		})
	}
}

// TestFirmwareObservation_UnmarshalJSON keeps schema validation separate from
// lenient SDK decoding so missing keys remain distinguishable from explicit nulls.
func TestFirmwareObservation_UnmarshalJSON(t *testing.T) {
	var observation APIFirmwareObservation
	observation.FromProto(testFirmwareActual(&corev1.ComponentFirmwareInstalled{
		Result: &corev1.ComponentFirmwareInstalled_Inventory{Inventory: &corev1.ComponentFirmwareInventory{
			Entries: []*corev1.ComponentFirmwareInventoryEntry{{Result: &corev1.ComponentFirmwareInventoryEntry_Component{
				Component: &corev1.ComponentFirmwareInstalledComponent{Name: cutil.GetPtr("")},
			}}},
		}},
	}))
	encoded, err := json.Marshal(observation)
	require.NoError(t, err)
	schema := testComponentSchema(t, "FirmwareObservation")
	var decoded standard.FirmwareObservation
	require.NoError(t, json.Unmarshal(encoded, &decoded))
	var valid map[string]any
	require.NoError(t, json.Unmarshal(encoded, &valid))
	require.NoError(t, schema.Validate(valid))

	// A JSON round trip alone cannot prove the nullable wrappers recorded presence.
	require.Len(t, decoded.Entries, 1)
	source, sourceSet := decoded.GetSourceOk()
	require.True(t, sourceSet)
	require.Nil(t, source)
	readError, errorSet := decoded.GetErrorOk()
	require.True(t, errorSet)
	require.Nil(t, readError)
	inventoryID, inventoryIDSet := decoded.Entries[0].GetInventoryIdOk()
	require.True(t, inventoryIDSet)
	require.Nil(t, inventoryID)
	reportedID, reportedIDSet := decoded.Entries[0].Component.Get().GetIdOk()
	require.True(t, reportedIDSet)
	require.Nil(t, reportedID)
	version, versionSet := decoded.Entries[0].Component.Get().GetVersionOk()
	require.True(t, versionSet)
	require.Nil(t, version)
	name, nameSet := decoded.Entries[0].Component.Get().GetNameOk()
	require.True(t, nameSet)
	require.NotNil(t, name)
	assert.Empty(t, *name)

	cases := []struct {
		name      string
		mutate    func(map[string]any)
		wantError string
		check     func(*testing.T, standard.FirmwareObservation)
	}{
		{
			// OpenAPI requires source; lenient SDK decoding still records omission.
			name:   "missing source",
			mutate: func(v map[string]any) { delete(v, "source") },
			check: func(t *testing.T, got standard.FirmwareObservation) {
				_, set := got.GetSourceOk()
				assert.False(t, set)
			},
		},
		{
			// Host configuration is an expectation origin, not an installed-firmware reader.
			name:   "configuration source is not a reader",
			mutate: func(v map[string]any) { v["source"] = "EffectiveHostConfiguration" },
			check: func(t *testing.T, got standard.FirmwareObservation) {
				assert.Equal(t, standard.FirmwareSource("EffectiveHostConfiguration"), got.GetSource())
			},
		},
		{
			// OpenAPI requires lookup identity; omission leaves its SDK wrapper unset.
			name:   "missing inventory identity",
			mutate: func(v map[string]any) { delete(v["entries"].([]any)[0].(map[string]any), "inventoryId") },
			check: func(t *testing.T, got standard.FirmwareObservation) {
				require.Len(t, got.Entries, 1)
				_, set := got.Entries[0].GetInventoryIdOk()
				assert.False(t, set)
			},
		},
		{
			// Reported identity has its own required key, separate from lookup identity.
			name: "missing reported identity",
			mutate: func(v map[string]any) {
				delete(v["entries"].([]any)[0].(map[string]any)["component"].(map[string]any), "id")
			},
			check: func(t *testing.T, got standard.FirmwareObservation) {
				require.Len(t, got.Entries, 1)
				_, set := got.Entries[0].Component.Get().GetIdOk()
				assert.False(t, set)
			},
		},
		{
			// Version is required even when unknown; omission must differ from explicit null.
			name: "missing version",
			mutate: func(v map[string]any) {
				delete(v["entries"].([]any)[0].(map[string]any)["component"].(map[string]any), "version")
			},
			check: func(t *testing.T, got standard.FirmwareObservation) {
				require.Len(t, got.Entries, 1)
				_, set := got.Entries[0].Component.Get().GetVersionOk()
				assert.False(t, set)
			},
		},
		{
			// OpenAPI requires error; omission leaves Error unset rather than explicit null.
			name:   "missing collection error",
			mutate: func(v map[string]any) { delete(v, "error") },
			check: func(t *testing.T, got standard.FirmwareObservation) {
				_, set := got.GetErrorOk()
				assert.False(t, set)
			},
		},
		{
			// OpenAPI requires an array for entries while lenient SDK decoding accepts null as nil.
			name:   "null entries",
			mutate: func(v map[string]any) { v["entries"] = nil },
			check: func(t *testing.T, got standard.FirmwareObservation) {
				assert.Nil(t, got.Entries)
			},
		},
		{
			// Format assertions reject a string that is not a receipt timestamp.
			name:      "invalid observed",
			mutate:    func(v map[string]any) { v["observed"] = "not-a-time" },
			wantError: "parsing time",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var payload map[string]any
			require.NoError(t, json.Unmarshal(encoded, &payload))
			tc.mutate(payload)
			require.Error(t, schema.Validate(payload))
			modified, err := json.Marshal(payload)
			require.NoError(t, err)

			var value standard.FirmwareObservation
			err = json.Unmarshal(modified, &value)

			if tc.wantError != "" {
				require.ErrorContains(t, err, tc.wantError)
				return
			}
			require.NoError(t, err)
			tc.check(t, value)
		})
	}
}

// TestExpectedFirmware_UnmarshalJSON protects required comparisons while
// distinguishing an unavailable result from an available empty comparison.
func TestExpectedFirmware_UnmarshalJSON(t *testing.T) {
	schema := testComponentSchema(t, "ExpectedFirmware")
	cases := []struct {
		name        string
		comparisons []APIFirmwareComparison
		omit        bool
	}{
		// Explicit null is a valid unavailable section; the SDK accessor reports non-nullness.
		{"unavailable", nil, false},
		// A successful empty read must survive as an array, including through the accessor.
		{"empty comparison", []APIFirmwareComparison{}, false},
		// A populated accessor must return its rows, not merely a non-nil slice.
		{"populated comparison", []APIFirmwareComparison{{ComponentName: cutil.GetPtr("GPU"), Status: "Matched"}}, false},
		// Nullable does not make the JSON key optional in OpenAPI.
		{"missing comparisons", nil, true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var expected APIExpectedFirmware
			expected.FromProto(nil)
			expected.Comparisons = tc.comparisons
			if tc.comparisons != nil {
				expected.Error = nil
			}
			encoded, err := json.Marshal(expected)
			require.NoError(t, err)
			var payload map[string]any
			require.NoError(t, json.Unmarshal(encoded, &payload))
			if tc.omit {
				delete(payload, "comparisons")
			}
			encoded, err = json.Marshal(payload)
			require.NoError(t, err)

			var decoded standard.ExpectedFirmware
			err = json.Unmarshal(encoded, &decoded)

			if tc.omit {
				require.NoError(t, err)
				require.Error(t, schema.Validate(payload))
				comparisons, nonNull := decoded.GetComparisonsOk()
				assert.False(t, nonNull)
				assert.Nil(t, comparisons)
				return
			}
			require.NoError(t, err)
			require.NoError(t, schema.Validate(payload))
			comparisons, nonNull := decoded.GetComparisonsOk()
			assert.Equal(t, tc.comparisons != nil, nonNull)
			assert.Equal(t, tc.comparisons == nil, comparisons == nil)
			if comparisons != nil {
				encodedRows, err := json.Marshal(comparisons)
				require.NoError(t, err)
				wantRows, err := json.Marshal(tc.comparisons)
				require.NoError(t, err)
				assert.JSONEq(t, string(wantRows), string(encodedRows))
			}
			readError, errorSet := decoded.GetErrorOk()
			require.True(t, errorSet)
			if tc.comparisons == nil {
				require.NotNil(t, readError)
				assert.Equal(t, standard.FIRMWAREREADERROR_UNSUPPORTED, *readError)
			} else {
				require.Nil(t, readError)
			}
		})
	}
}

// TestExpectedHostFirmwareComponent_UnmarshalJSON distinguishes required typed
// identity from missing identity and a configured version from missing evidence.
func TestExpectedHostFirmwareComponent_UnmarshalJSON(t *testing.T) {
	schema := testComponentSchema(t, "ExpectedHostFirmwareComponent")
	// An explicit null type must keep its presence bit for older Core producers.
	var available standard.ExpectedHostFirmwareComponent
	validJSON := `{"type":null,"driveModel":null,"version":"1.0"}`
	require.NoError(t, json.Unmarshal([]byte(validJSON), &available))
	var valid any
	require.NoError(t, json.Unmarshal([]byte(validJSON), &valid))
	require.NoError(t, schema.Validate(valid))
	componentType, typeSet := available.GetTypeOk()
	require.True(t, typeSet)
	require.Nil(t, componentType)
	driveModel, driveModelSet := available.GetDriveModelOk()
	require.True(t, driveModelSet)
	require.Nil(t, driveModel)
	cases := []struct {
		name    string
		payload string
		check   func(*testing.T, standard.ExpectedHostFirmwareComponent)
	}{
		// OpenAPI requires type; omitting it leaves Type unset in the SDK.
		{
			name:    "missing type",
			payload: `{"driveModel":null,"version":"1.0"}`,
			check: func(t *testing.T, got standard.ExpectedHostFirmwareComponent) {
				_, set := got.GetTypeOk()
				assert.False(t, set)
			},
		},
		// OpenAPI requires driveModel; omitting it leaves DriveModel unset in the SDK.
		{
			name:    "missing drive model",
			payload: `{"type":null,"version":"1.0"}`,
			check: func(t *testing.T, got standard.ExpectedHostFirmwareComponent) {
				_, set := got.GetDriveModelOk()
				assert.False(t, set)
			},
		},
		// OpenAPI requires a non-null version while lenient SDK decoding yields empty string.
		{
			name:    "null version",
			payload: `{"type":null,"driveModel":null,"version":null}`,
			check: func(t *testing.T, got standard.ExpectedHostFirmwareComponent) {
				assert.Empty(t, got.GetVersion())
			},
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var data any
			require.NoError(t, json.Unmarshal([]byte(tc.payload), &data))
			require.Error(t, schema.Validate(data))

			var decoded standard.ExpectedHostFirmwareComponent
			err := json.Unmarshal([]byte(tc.payload), &decoded)
			require.NoError(t, err)
			tc.check(t, decoded)
		})
	}
}

// testFirmwareActual wraps Core evidence in Flow's value result.
func testFirmwareActual(value *corev1.ComponentFirmwareInstalled) *flowv1.FirmwareActualDetails {
	return &flowv1.FirmwareActualDetails{Result: &flowv1.FirmwareActualDetails_Value{Value: value}}
}

// testFirmwareDesired wraps independently collected expectation evidence.
func testFirmwareDesired(value *corev1.ComponentFirmwareExpected) *flowv1.FirmwareDesiredDetails {
	return &flowv1.FirmwareDesiredDetails{Result: &flowv1.FirmwareDesiredDetails_Value{Value: value}}
}

// assertFirmwareJSON checks the exact response, its published schema, and
// generated SDK round trip so null handling cannot silently discard data.
func assertFirmwareJSON[T any](t *testing.T, schema *jsonschema.Schema, value any, want string) {
	t.Helper()
	encoded := assertFirmwareSchemaAndSDK[T](t, schema, value)
	assert.JSONEq(t, want, string(encoded))
}

// assertFirmwareSchemaAndSDK checks the published schema and SDK round trip.
// Callers can assert exact JSON separately when they have an independent expected value.
func assertFirmwareSchemaAndSDK[T any](t *testing.T, schema *jsonschema.Schema, value any) []byte {
	t.Helper()
	encoded, err := json.Marshal(value)
	require.NoError(t, err)
	var response any
	require.NoError(t, json.Unmarshal(encoded, &response))
	require.NoError(t, schema.Validate(response))

	var decoded T
	require.NoError(t, json.Unmarshal(encoded, &decoded))
	roundTrip, err := json.Marshal(decoded)
	require.NoError(t, err)
	assert.JSONEq(t, string(encoded), string(roundTrip))
	return encoded
}

// testFirmwareTask supplies distinct internal and public identities so conversion
// tests catch UUID fallback, and request metadata independent of target membership.
func testFirmwareTask() *flowv1.FirmwareTaskDetails {
	return &flowv1.FirmwareTaskDetails{
		Id: &flowv1.UUID{Id: "bbbbbbbb-2222-4222-8222-222222222222"}, RackId: &flowv1.UUID{Id: "11111111-1111-4111-8111-111111111111"},
		Operation: flowv1.FirmwareControlOperation_FIRMWARE_CONTROL_OPERATION_DOWNGRADE, Status: flowv1.TaskStatus_TASK_STATUS_WAITING,
		CreatedAt: timestamppb.New(time.Unix(100, 0)), UpdatedAt: timestamppb.New(time.Unix(200, 0)),
		Targets: &flowv1.ComponentsByType{Groups: []*flowv1.ComponentsForType{
			{Type: flowv1.ComponentType_COMPONENT_TYPE_COMPUTE, ComponentIds: []*flowv1.UUID{{Id: "22222222-2222-4222-8222-222222222222"}, {Id: "33333333-3333-4333-8333-333333333333"}}},
			{Type: flowv1.ComponentType_COMPONENT_TYPE_POWERSHELF, ComponentIds: []*flowv1.UUID{{Id: "44444444-4444-4444-8444-444444444444"}}},
		}},
		ExternalTargets: &flowv1.FirmwareTaskExternalTargets{RackId: "rack-public", Targets: []*flowv1.ExternalRef{
			{Type: flowv1.ComponentType_COMPONENT_TYPE_COMPUTE, Id: "compute-z"},
			{Type: flowv1.ComponentType_COMPONENT_TYPE_COMPUTE, Id: "compute-a"},
			{Type: flowv1.ComponentType_COMPONENT_TYPE_POWERSHELF, Id: "shelf-public"},
		}},
		RequestedTargets: &flowv1.FirmwareRequestedTargets{Selection: &flowv1.FirmwareRequestedTargets_ByType{ByType: &flowv1.FirmwareTargetsByType{Entries: []*flowv1.FirmwareTargetForType{
			{ComponentType: flowv1.ComponentType_COMPONENT_TYPE_COMPUTE, Target: &flowv1.FirmwareTargetMetadata{Kind: flowv1.FirmwareTargetKind_FIRMWARE_TARGET_KIND_VERSION, Value: "24.10-vendor"}},
			{ComponentType: flowv1.ComponentType_COMPONENT_TYPE_NVSWITCH, Target: &flowv1.FirmwareTargetMetadata{Kind: flowv1.FirmwareTargetKind_FIRMWARE_TARGET_KIND_MANIFEST, Value: "manifest-24.10"}},
		}}}},
		SubTargets: []string{"BMC", "BIOS"}, OverrideReadinessCheck: true, OverrideVersionCheck: false,
		StartTime: cutil.GetPtr(int64(400)), EndTime: cutil.GetPtr(int64(500)),
		WaitingContext: &flowv1.FirmwareTaskWaitingContext{
			ActiveConflicts: []*flowv1.TaskBrief{{Id: &flowv1.UUID{Id: "aaaaaaaa-1111-4111-8111-111111111111"}, Kind: flowv1.TaskKind_TASK_KIND_POWER_CONTROL, Status: flowv1.TaskStatus_TASK_STATUS_RUNNING}},
			EarlierWaiting:  []*flowv1.TaskBrief{{Id: &flowv1.UUID{Id: "cccccccc-3333-4333-8333-333333333333"}, Kind: flowv1.TaskKind_TASK_KIND_BRING_UP, Status: flowv1.TaskStatus_TASK_STATUS_WAITING}},
		},
	}
}

// TestAPIFirmwareReadError_FromCoreProto keeps internal tracking failures in one
// public category so clients do not depend on the selected backend's job protocol.
func TestAPIFirmwareReadError_FromCoreProto(t *testing.T) {
	for _, tc := range []struct {
		name string
		code corev1.ComponentFirmwareErrorCode
	}{
		// Failure to load tracked work is a read failure, not an update failure.
		{"tracking", corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_TRACKING_READ_FAILED},
		// A missing remote job does not prove what happened to its update.
		{"missing job", corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_JOB_NOT_FOUND},
		// A failed poll likewise leaves execution state unknown.
		{"poll", corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_POLL_FAILED},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var got APIFirmwareReadError
			got.FromCoreProto(tc.code)

			assert.Equal(t, APIFirmwareReadError("ReadFailed"), got)
		})
	}
}

// TestAPIFirmwareOperations_FromProto protects independent reads and evidence
// categories so a failed rack lookup cannot hide a running job or saved request.
func TestAPIFirmwareOperations_FromProto(t *testing.T) {
	schema := testComponentSchema(t, "FirmwareOperations")
	cases := []struct {
		name  string
		input *flowv1.FirmwareOperations
		check func(*testing.T, APIFirmwareOperations)
	}{
		{
			// Different request, current, and backend handles must not be joined.
			name: "public actions omit internal diagnostics",
			input: &flowv1.FirmwareOperations{
				Actions: &flowv1.FirmwareActionDetails{Result: &flowv1.FirmwareActionDetails_Value{Value: &corev1.ComponentFirmwareActions{
					Stored: &corev1.ComponentStoredFirmwareActions{
						Current: []*corev1.ComponentCurrentFirmwareWork{{
							Target: &corev1.ComponentFirmwareWorkTarget{Target: &corev1.ComponentFirmwareWorkTarget_Nvos{Nvos: &corev1.ComponentNvosFirmwareTarget{ObjectId: cutil.GetPtr("image-object"), Version: cutil.GetPtr("24.10")}}},
							JobId:  cutil.GetPtr("image-current"), StartedAt: timestamppb.New(time.Unix(100, 0)), PasswordRecoveryJobId: cutil.GetPtr("recovery-current"),
						}},
						OutstandingRequests: []*corev1.ComponentFirmwareRequest{{
							Source:      corev1.ComponentFirmwareRequestSource_COMPONENT_FIRMWARE_REQUEST_SOURCE_SWITCH_REPROVISION,
							Target:      &corev1.ComponentFirmwareWorkTarget{Target: &corev1.ComponentFirmwareWorkTarget_FirmwareObject{FirmwareObject: &corev1.ComponentFirmwareObjectTarget{ObjectId: cutil.GetPtr("replacement-object")}}},
							RequestedAt: timestamppb.New(time.Unix(200, 0)), Initiator: cutil.GetPtr(""),
						}},
						// The owning rack is absent, but its member's saved evidence survives.
						RackContextError: &corev1.ComponentFirmwareError{Code: corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_NOT_FOUND, Message: "secret credential diagnostic"},
					},
					Backend: &corev1.ComponentFirmwareBackendWork{
						Source: cutil.GetPtr(corev1.ComponentFirmwareSource_COMPONENT_FIRMWARE_SOURCE_RMS), ObservedAt: timestamppb.New(time.Unix(300, 0)),
						// Keep the producer's kind order, with IDs that expose accidental lexical sorting.
						ActiveJobs: []*corev1.ComponentFirmwareActiveJob{
							{Kind: corev1.ComponentFirmwareJobKind_COMPONENT_FIRMWARE_JOB_KIND_FIRMWARE_OBJECT, JobId: "z-object-observed", State: corev1.ComponentFirmwareActiveJobState_COMPONENT_FIRMWARE_ACTIVE_JOB_STATE_QUEUED},
							{Kind: corev1.ComponentFirmwareJobKind_COMPONENT_FIRMWARE_JOB_KIND_SWITCH_SYSTEM_IMAGE, JobId: "a-image-observed", State: corev1.ComponentFirmwareActiveJobState_COMPONENT_FIRMWARE_ACTIVE_JOB_STATE_VERIFYING},
						},
						UnresolvedReferences: []*corev1.ComponentFirmwareUnresolvedReference{{Kind: corev1.ComponentFirmwareJobKind_COMPONENT_FIRMWARE_JOB_KIND_FIRMWARE_OBJECT, JobId: "retained-object-job", Error: &corev1.ComponentFirmwareError{Code: corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_JOB_NOT_FOUND, Message: "secret backend diagnostic"}}},
						LocalStage:           &corev1.ComponentFirmwareLocalStage{State: corev1.ComponentFirmwareLocalStageState_COMPONENT_FIRMWARE_LOCAL_STAGE_STATE_QUEUED, SystemImageJobId: "preceding-image"},
					},
				}}},
				Tasks: &flowv1.FirmwareTaskDetailsList{Entries: []*flowv1.FirmwareTaskDetails{
					// A purged target must not hide this task or its healthy sibling.
					{Id: &flowv1.UUID{Id: "eeeeeeee-1111-4111-8111-111111111111"}, CreatedAt: timestamppb.New(time.Unix(50, 0)), Status: flowv1.TaskStatus_TASK_STATUS_RUNNING, Operation: flowv1.FirmwareControlOperation_FIRMWARE_CONTROL_OPERATION_UPGRADE, ExternalTargets: &flowv1.FirmwareTaskExternalTargets{Error: cutil.GetPtr(flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_NOT_LINKED)}},
					testFirmwareTask(),
				}},
			},
			check: func(t *testing.T, got APIFirmwareOperations) {
				require.Len(t, got.Actions, 5)
				assert.Equal(t, []APIFirmwareActionKind{"Current", "Request", "Job", "Job", "Unresolved"}, []APIFirmwareActionKind{got.Actions[0].Kind, got.Actions[1].Kind, got.Actions[2].Kind, got.Actions[3].Kind, got.Actions[4].Kind})
				require.NotNil(t, got.ActionsError)
				assert.Equal(t, &APIFirmwareActionReadErrors{RackContext: cutil.GetPtr[APIFirmwareReadError]("NotFound")}, got.ActionsError)
				assert.Equal(t, "image-current", *got.Actions[0].Current.JobID)
				assert.Equal(t, "image-object", *got.Actions[0].Current.Target.NVOS.ObjectID)
				assert.Equal(t, "24.10", *got.Actions[0].Current.Target.NVOS.Version)
				assert.Equal(t, time.Unix(100, 0).UTC(), *got.Actions[0].Current.Started)
				assert.Equal(t, APIFirmwareRequestSource("SwitchReprovision"), got.Actions[1].Request.Source)
				assert.Equal(t, "replacement-object", *got.Actions[1].Request.Target.FirmwareObject.ObjectID)
				assert.Equal(t, time.Unix(200, 0).UTC(), *got.Actions[1].Request.Requested)
				assert.Equal(t, cutil.GetPtr(""), got.Actions[1].Request.Initiator)
				assert.Equal(t, &APIFirmwareJob{Kind: "FirmwareObject", JobID: "z-object-observed", State: "Queued", Observed: cutil.GetPtr(time.Unix(300, 0).UTC())}, got.Actions[2].Job)
				assert.Equal(t, &APIFirmwareJob{Kind: "SwitchSystemImage", JobID: "a-image-observed", State: "Verifying", Observed: cutil.GetPtr(time.Unix(300, 0).UTC())}, got.Actions[3].Job)
				assert.Equal(t, &APIFirmwareUnresolvedReference{Kind: "FirmwareObject", JobID: "retained-object-job", Error: "ReadFailed", Observed: cutil.GetPtr(time.Unix(300, 0).UTC())}, got.Actions[4].Unresolved)

				require.Len(t, got.Tasks, 2)
				assert.Equal(t, "eeeeeeee-1111-4111-8111-111111111111", got.Tasks[0].ID)
				assert.Equal(t, APITaskStatus("Running"), got.Tasks[0].Status)
				assert.Equal(t, APIFirmwareTaskOperation("Upgrade"), got.Tasks[0].Operation)
				assert.Nil(t, got.Tasks[0].Targets)
				assert.Equal(t, cutil.GetPtr[APIFirmwareReadError]("NotLinked"), got.Tasks[0].TargetsError)
				assert.Nil(t, got.Tasks[1].TargetsError)
				assert.Equal(t, "rack-public", *got.Tasks[1].RackID)
				assert.Nil(t, got.TasksError)
			},
		},
		{
			// Missing evidence from an older producer must not claim successful empty work.
			name: "absent sections",
			check: func(t *testing.T, got APIFirmwareOperations) {
				assert.Equal(t, &APIFirmwareActionReadErrors{Read: cutil.GetPtr[APIFirmwareReadError]("Unsupported")}, got.ActionsError)
				assert.Equal(t, cutil.GetPtr[APIFirmwareReadError]("Unsupported"), got.TasksError)
				assert.Empty(t, got.Actions)
				assert.Empty(t, got.Tasks)
			},
		},
		{
			// Successful empty reads have no synthetic action or failure category.
			name:  "successful empty sections",
			input: &flowv1.FirmwareOperations{Actions: &flowv1.FirmwareActionDetails{Result: &flowv1.FirmwareActionDetails_Value{Value: &corev1.ComponentFirmwareActions{Stored: &corev1.ComponentStoredFirmwareActions{}, Backend: &corev1.ComponentFirmwareBackendWork{}}}}, Tasks: &flowv1.FirmwareTaskDetailsList{}},
			check: func(t *testing.T, got APIFirmwareOperations) {
				assert.Nil(t, got.ActionsError)
				assert.Nil(t, got.TasksError)
				assert.Empty(t, got.Actions)
				assert.Empty(t, got.Tasks)
			},
		},
		{
			// A local sample remains internal even beside a tracking read failure;
			// it must not create an empty action in the public response.
			name: "local stage is not a public action",
			input: &flowv1.FirmwareOperations{Actions: &flowv1.FirmwareActionDetails{Result: &flowv1.FirmwareActionDetails_Value{Value: &corev1.ComponentFirmwareActions{Backend: &corev1.ComponentFirmwareBackendWork{
				Source: cutil.GetPtr(corev1.ComponentFirmwareSource_COMPONENT_FIRMWARE_SOURCE_RMS), ObservedAt: timestamppb.New(time.Unix(350, 0)),
				LocalStage: &corev1.ComponentFirmwareLocalStage{State: corev1.ComponentFirmwareLocalStageState_COMPONENT_FIRMWARE_LOCAL_STAGE_STATE_SUBMITTING, SystemImageJobId: "image-still-tracked"},
				Error:      &corev1.ComponentFirmwareError{Code: corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_TRACKING_READ_FAILED, Message: "secret transport error"},
			}}}}, Tasks: &flowv1.FirmwareTaskDetailsList{Error: cutil.GetPtr(flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_LIMIT_EXCEEDED)}},
			check: func(t *testing.T, got APIFirmwareOperations) {
				assert.Equal(t, &APIFirmwareActionReadErrors{Stored: cutil.GetPtr[APIFirmwareReadError]("Unsupported"), Backend: cutil.GetPtr[APIFirmwareReadError]("ReadFailed")}, got.ActionsError)
				assert.Empty(t, got.Actions)

				assert.Equal(t, cutil.GetPtr[APIFirmwareReadError]("LimitExceeded"), got.TasksError)
				assert.Empty(t, got.Tasks)
			},
		},
		{
			// Missing stored evidence must not erase an independently observed job.
			name: "backend job survives missing stored actions",
			input: &flowv1.FirmwareOperations{Actions: &flowv1.FirmwareActionDetails{Result: &flowv1.FirmwareActionDetails_Value{Value: &corev1.ComponentFirmwareActions{Backend: &corev1.ComponentFirmwareBackendWork{
				ActiveJobs: []*corev1.ComponentFirmwareActiveJob{{Kind: corev1.ComponentFirmwareJobKind_COMPONENT_FIRMWARE_JOB_KIND_FIRMWARE_OBJECT, JobId: "observed-job", State: corev1.ComponentFirmwareActiveJobState_COMPONENT_FIRMWARE_ACTIVE_JOB_STATE_QUEUED}},
			}}}}, Tasks: &flowv1.FirmwareTaskDetailsList{}},
			check: func(t *testing.T, got APIFirmwareOperations) {
				assert.Equal(t, &APIFirmwareActionReadErrors{Stored: cutil.GetPtr[APIFirmwareReadError]("Unsupported")}, got.ActionsError)
				assert.Equal(t, []APIFirmwareAction{{Kind: "Job", Job: &APIFirmwareJob{Kind: "FirmwareObject", JobID: "observed-job", State: "Queued"}}}, got.Actions)
			},
		},
		{
			// A direct partial envelope retains its stored version at the model boundary.
			// This does not claim that Flow forwards omitted action siblings.
			name:  "legacy host target survives missing backend evidence",
			input: &flowv1.FirmwareOperations{Actions: &flowv1.FirmwareActionDetails{Result: &flowv1.FirmwareActionDetails_Value{Value: &corev1.ComponentFirmwareActions{Stored: &corev1.ComponentStoredFirmwareActions{Current: []*corev1.ComponentCurrentFirmwareWork{{Target: &corev1.ComponentFirmwareWorkTarget{Target: &corev1.ComponentFirmwareWorkTarget_Host{Host: &corev1.ComponentHostFirmwareTarget{Component: cutil.GetPtr("bmc"), Version: cutil.GetPtr("1.2")}}}}}}}}}, Tasks: &flowv1.FirmwareTaskDetailsList{}},
			check: func(t *testing.T, got APIFirmwareOperations) {
				assert.Equal(t, &APIFirmwareActionReadErrors{Backend: cutil.GetPtr[APIFirmwareReadError]("Unsupported")}, got.ActionsError)
				require.Len(t, got.Actions, 1)
				assert.Equal(t, &APIFirmwareCurrentWork{Target: &APIFirmwareActionTarget{Host: &APIFirmwareHostTarget{Version: cutil.GetPtr("1.2")}}}, got.Actions[0].Current)
			},
		},
		{
			// A Flow failure has no nested Core result from which to claim availability.
			name:  "aggregate read failure",
			input: &flowv1.FirmwareOperations{Actions: &flowv1.FirmwareActionDetails{Result: &flowv1.FirmwareActionDetails_Error{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_DEADLINE_EXCEEDED}}, Tasks: &flowv1.FirmwareTaskDetailsList{Entries: []*flowv1.FirmwareTaskDetails{testFirmwareTask()}}},
			check: func(t *testing.T, got APIFirmwareOperations) {
				assert.Equal(t, &APIFirmwareActionReadErrors{Read: cutil.GetPtr[APIFirmwareReadError]("DeadlineExceeded")}, got.ActionsError)
				assert.Empty(t, got.Actions)
				assert.Nil(t, got.TasksError)
				require.Len(t, got.Tasks, 1)
				assert.Equal(t, "bbbbbbbb-2222-4222-8222-222222222222", got.Tasks[0].ID)
			},
		},
		{
			// A failed managed-member read must not suppress independently tracked work.
			name: "stored read fails beside healthy backend",
			input: &flowv1.FirmwareOperations{
				Actions: &flowv1.FirmwareActionDetails{Result: &flowv1.FirmwareActionDetails_Value{Value: &corev1.ComponentFirmwareActions{
					Stored: &corev1.ComponentStoredFirmwareActions{Error: &corev1.ComponentFirmwareError{Code: corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_NOT_FOUND}},
					Backend: &corev1.ComponentFirmwareBackendWork{ActiveJobs: []*corev1.ComponentFirmwareActiveJob{
						{Kind: corev1.ComponentFirmwareJobKind_COMPONENT_FIRMWARE_JOB_KIND_FIRMWARE_OBJECT, JobId: "retained-backend-job", State: corev1.ComponentFirmwareActiveJobState_COMPONENT_FIRMWARE_ACTIVE_JOB_STATE_IN_PROGRESS},
					}},
				}}},
				Tasks: &flowv1.FirmwareTaskDetailsList{},
			},
			check: func(t *testing.T, got APIFirmwareOperations) {
				assert.Equal(t, &APIFirmwareActionReadErrors{Stored: cutil.GetPtr[APIFirmwareReadError]("NotFound")}, got.ActionsError)
				assert.Equal(t, []APIFirmwareAction{{Kind: "Job", Job: &APIFirmwareJob{Kind: "FirmwareObject", JobID: "retained-backend-job", State: "InProgress"}}}, got.Actions)
				assert.Nil(t, got.TasksError)
			},
		},
		{
			// Typed current work and a request without a target exercise parent wiring and nullable SDK fields.
			name: "typed current target and sparse request",
			input: &flowv1.FirmwareOperations{
				Actions: &flowv1.FirmwareActionDetails{Result: &flowv1.FirmwareActionDetails_Value{Value: &corev1.ComponentFirmwareActions{
					Stored: &corev1.ComponentStoredFirmwareActions{
						Current: []*corev1.ComponentCurrentFirmwareWork{{Target: &corev1.ComponentFirmwareWorkTarget{Target: &corev1.ComponentFirmwareWorkTarget_Host{Host: &corev1.ComponentHostFirmwareTarget{
							ComponentRef: &corev1.HostFirmwareComponentRef{Type: corev1.HostFirmwareComponentType_HOST_FIRMWARE_COMPONENT_TYPE_DRIVE, DriveModel: cutil.GetPtr("vendor drive")}, Version: cutil.GetPtr(""),
						}}}}},
						OutstandingRequests: []*corev1.ComponentFirmwareRequest{{Source: corev1.ComponentFirmwareRequestSource_COMPONENT_FIRMWARE_REQUEST_SOURCE_HOST_REPROVISION}},
					},
					Backend: &corev1.ComponentFirmwareBackendWork{},
				}}},
				Tasks: &flowv1.FirmwareTaskDetailsList{},
			},
			check: func(t *testing.T, got APIFirmwareOperations) {
				assert.Equal(t, []APIFirmwareAction{
					{Kind: "Current", Current: &APIFirmwareCurrentWork{Target: &APIFirmwareActionTarget{Host: &APIFirmwareHostTarget{Type: cutil.GetPtr(HostFirmwareComponentTypeDrive), DriveModel: cutil.GetPtr("vendor drive"), Version: cutil.GetPtr("")}}}},
					{Kind: "Request", Request: &APIFirmwareRequest{Source: "HostReprovision"}},
				}, got.Actions)
			},
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			// Seed stale data so nil, failure, and empty responses must replace it.
			got := APIFirmwareOperations{
				Actions: []APIFirmwareAction{{Kind: "Current", Current: &APIFirmwareCurrentWork{}}}, Tasks: []APIFirmwareTask{{ID: "stale"}},
				ActionsError: &APIFirmwareActionReadErrors{Read: cutil.GetPtr[APIFirmwareReadError]("ReadFailed")}, TasksError: cutil.GetPtr[APIFirmwareReadError]("ReadFailed"),
			}
			got.FromProto(tc.input)

			tc.check(t, got)
			require.NotNil(t, got.Actions)
			require.NotNil(t, got.Tasks)
			encoded := assertFirmwareSchemaAndSDK[standard.FirmwareOperations](t, schema, got)
			assert.NotContains(t, string(encoded), "secret")
			assert.NotContains(t, string(encoded), "localStage")
			assert.NotContains(t, string(encoded), "passwordRecoveryJobId")
			assert.NotContains(t, string(encoded), "recovery-current")
			assert.NotContains(t, string(encoded), "RMS")
		})
	}
}

// TestAPIFirmwareTask_FromProto protects complete inventory selection and request
// metadata while keeping Waiting distinct from admitted Pending through context.
func TestAPIFirmwareTask_FromProto(t *testing.T) {
	schema := testComponentSchema(t, "FirmwareTask")
	cases := []struct {
		name   string
		mutate func(*flowv1.FirmwareTaskDetails)
		check  func(*testing.T, APIFirmwareTask)
	}{
		{
			// Public IDs sort independently of internal UUIDs; typed requests do not imply membership.
			name: "complete selection and safe requested metadata",
			check: func(t *testing.T, got APIFirmwareTask) {
				assert.Equal(t, "bbbbbbbb-2222-4222-8222-222222222222", got.ID)
				assert.Equal(t, APIFirmwareTaskOperation("Downgrade"), got.Operation)
				assert.Equal(t, APITaskStatus("Pending"), got.Status)
				assert.Equal(t, []APITaskTargetGroup{{Type: "Compute", ComponentIDs: []string{"compute-a", "compute-z"}}, {Type: "PowerShelf", ComponentIDs: []string{"shelf-public"}}}, got.Targets)
				assert.Equal(t, &APIFirmwareRequestedTargets{ByType: []APIFirmwareTargetForType{{Type: "Compute", Target: APIFirmwareTargetMetadata{Kind: "Version", Value: cutil.GetPtr("24.10-vendor")}}, {Type: "NVSwitch", Target: APIFirmwareTargetMetadata{Kind: "Manifest", Value: cutil.GetPtr("manifest-24.10")}}}}, got.RequestedTargets)
				assert.Equal(t, []string{"BMC", "BIOS"}, got.SubTargets)
				assert.True(t, got.OverrideReadinessCheck)
				assert.False(t, got.OverrideVersionCheck)
				assert.Equal(t, cutil.GetPtr(time.Unix(400, 0).UTC()), got.RequestedWindowStart)
				assert.Equal(t, cutil.GetPtr(time.Unix(500, 0).UTC()), got.RequestedWindowEnd)
				assert.Equal(t, time.Unix(100, 0).UTC(), *got.Created)
				assert.Equal(t, time.Unix(200, 0).UTC(), *got.Updated)
				assert.Nil(t, got.Started)
				require.NotNil(t, got.WaitingContext)
				assert.Nil(t, got.WaitingContext.Error)
				assert.Equal(t, []APITaskSummary{{ID: "aaaaaaaa-1111-4111-8111-111111111111", Type: "PowerControl", Status: "Running"}}, got.WaitingContext.ActiveConflicts)
				assert.Equal(t, []APITaskSummary{{ID: "cccccccc-3333-4333-8333-333333333333", Type: "BringUp", Status: "Pending"}}, got.WaitingContext.EarlierWaiting)
			},
		},
		{
			// An omitted start and recorded zero end both mean no requested bound.
			name: "missing start and zero end",
			mutate: func(p *flowv1.FirmwareTaskDetails) {
				p.StartTime, p.EndTime = nil, cutil.GetPtr(int64(0))
			},
			check: func(t *testing.T, got APIFirmwareTask) {
				assert.Nil(t, got.RequestedWindowStart)
				assert.Nil(t, got.RequestedWindowEnd)
			},
		},
		{
			// A zero start and omitted end also clear any previous bounds.
			name: "zero start and missing end",
			mutate: func(p *flowv1.FirmwareTaskDetails) {
				p.StartTime, p.EndTime = cutil.GetPtr(int64(0)), nil
			},
			check: func(t *testing.T, got APIFirmwareTask) {
				assert.Nil(t, got.RequestedWindowStart)
				assert.Nil(t, got.RequestedWindowEnd)
			},
		},
		{
			// An omitted end must not suppress the independently requested start.
			name: "valid start and missing end",
			mutate: func(p *flowv1.FirmwareTaskDetails) {
				p.EndTime = nil
			},
			check: func(t *testing.T, got APIFirmwareTask) {
				assert.Equal(t, cutil.GetPtr(time.Unix(400, 0).UTC()), got.RequestedWindowStart)
				assert.Nil(t, got.RequestedWindowEnd)
			},
		},
		{
			// A stored zero start must not suppress the independently requested end.
			name: "zero start and valid end",
			mutate: func(p *flowv1.FirmwareTaskDetails) {
				p.StartTime = cutil.GetPtr(int64(0))
			},
			check: func(t *testing.T, got APIFirmwareTask) {
				assert.Nil(t, got.RequestedWindowStart)
				assert.Equal(t, cutil.GetPtr(time.Unix(500, 0).UTC()), got.RequestedWindowEnd)
			},
		},
		{
			// Both ends of the supported range are valid, including Go's zero time.
			name: "requested window at timestamp bounds",
			mutate: func(p *flowv1.FirmwareTaskDetails) {
				p.StartTime, p.EndTime = cutil.GetPtr(int64(-62135596800)), cutil.GetPtr(int64(253402300799))
			},
			check: func(t *testing.T, got APIFirmwareTask) {
				assert.Equal(t, cutil.GetPtr(time.Date(1, 1, 1, 0, 0, 0, 0, time.UTC)), got.RequestedWindowStart)
				assert.Equal(t, cutil.GetPtr(time.Date(9999, 12, 31, 23, 59, 59, 0, time.UTC)), got.RequestedWindowEnd)
			},
		},
		{
			// An out-of-range start becomes null without discarding the valid end.
			name: "start before timestamp range retains end",
			mutate: func(p *flowv1.FirmwareTaskDetails) {
				p.StartTime = cutil.GetPtr(int64(-62135596801))
			},
			check: func(t *testing.T, got APIFirmwareTask) {
				assert.Nil(t, got.RequestedWindowStart)
				assert.Equal(t, cutil.GetPtr(time.Unix(500, 0).UTC()), got.RequestedWindowEnd)
			},
		},
		{
			// An out-of-range end becomes null without discarding the valid start.
			name: "end after timestamp range retains start",
			mutate: func(p *flowv1.FirmwareTaskDetails) {
				p.EndTime = cutil.GetPtr(int64(253402300800))
			},
			check: func(t *testing.T, got APIFirmwareTask) {
				assert.Equal(t, cutil.GetPtr(time.Unix(400, 0).UTC()), got.RequestedWindowStart)
				assert.Nil(t, got.RequestedWindowEnd)
			},
		},
		{
			// An unrecognized producer status must not masquerade as pending work.
			name:   "unrecognized task status",
			mutate: func(p *flowv1.FirmwareTaskDetails) { p.Status = flowv1.TaskStatus(99) },
			check:  func(t *testing.T, got APIFirmwareTask) { assert.Equal(t, APITaskStatus("Unknown"), got.Status) },
		},
		{
			// Incomplete external success cannot expose a partial selection or UUID fallback.
			name: "incomplete external target selection",
			mutate: func(p *flowv1.FirmwareTaskDetails) {
				p.ExternalTargets.Targets = p.ExternalTargets.Targets[:len(p.ExternalTargets.Targets)-1]
			},
			check: func(t *testing.T, got APIFirmwareTask) {
				assert.Nil(t, got.Targets)
				assert.Nil(t, got.RackID)
				assert.Equal(t, cutil.GetPtr[APIFirmwareReadError]("InvalidResponse"), got.TargetsError)
				assert.NotNil(t, got.RequestedTargets)
			},
		},
		{
			// Losing target inventory must not hide a Waiting task's scheduling context.
			name: "waiting task retains context when targets are not linked",
			mutate: func(p *flowv1.FirmwareTaskDetails) {
				p.ExternalTargets = &flowv1.FirmwareTaskExternalTargets{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_NOT_LINKED.Enum()}
			},
			check: func(t *testing.T, got APIFirmwareTask) {
				assert.Equal(t, APITaskStatus("Pending"), got.Status)
				assert.Nil(t, got.RackID)
				assert.Nil(t, got.Targets)
				assert.Equal(t, cutil.GetPtr[APIFirmwareReadError]("NotLinked"), got.TargetsError)
				require.NotNil(t, got.WaitingContext)
				assert.Nil(t, got.WaitingContext.Error)
				assert.Equal(t, []APITaskSummary{{ID: "aaaaaaaa-1111-4111-8111-111111111111", Type: "PowerControl", Status: "Running"}}, got.WaitingContext.ActiveConflicts)
				assert.Equal(t, []APITaskSummary{{ID: "cccccccc-3333-4333-8333-333333333333", Type: "BringUp", Status: "Pending"}}, got.WaitingContext.EarlierWaiting)
			},
		},
		{
			// Missing inventory support preserves the task but cannot expose internal identities.
			name: "external identities unavailable",
			mutate: func(p *flowv1.FirmwareTaskDetails) {
				p.ExternalTargets = nil
				p.Operation = flowv1.FirmwareControlOperation(99)
			},
			check: func(t *testing.T, got APIFirmwareTask) {
				assert.Nil(t, got.Targets)
				assert.Nil(t, got.RackID)
				assert.Equal(t, cutil.GetPtr[APIFirmwareReadError]("Unsupported"), got.TargetsError)
				assert.Equal(t, APIFirmwareTaskOperation("Unknown"), got.Operation)
			},
		},
		{
			// The section wrapper must reject a missing rack before using the shared matcher.
			name: "external rack identity absent",
			mutate: func(p *flowv1.FirmwareTaskDetails) {
				p.ExternalTargets.RackId = ""
			},
			check: func(t *testing.T, got APIFirmwareTask) {
				assert.Nil(t, got.Targets)
				assert.Nil(t, got.RackID)
				assert.Equal(t, cutil.GetPtr[APIFirmwareReadError]("InvalidResponse"), got.TargetsError)
			},
		},
		{
			// An available empty selection must serialize as [], not unavailable inventory.
			name: "available empty selection",
			mutate: func(p *flowv1.FirmwareTaskDetails) {
				p.Targets, p.ExternalTargets.Targets = nil, nil
				p.Operation = flowv1.FirmwareControlOperation_FIRMWARE_CONTROL_OPERATION_ROLLBACK
				// The inverse flag pair protects each assignment, including version-check bypass.
				p.OverrideReadinessCheck, p.OverrideVersionCheck = false, true
			},
			check: func(t *testing.T, got APIFirmwareTask) {
				assert.Equal(t, []APITaskTargetGroup{}, got.Targets)
				assert.Equal(t, cutil.GetPtr("rack-public"), got.RackID)
				assert.Nil(t, got.TargetsError)
				assert.Equal(t, APIFirmwareTaskOperation("Rollback"), got.Operation)
				assert.False(t, got.OverrideReadinessCheck)
				assert.True(t, got.OverrideVersionCheck)
			},
		},
		{
			// A failed scheduling read cannot publish its partial task lists as complete.
			name: "waiting context read fails",
			mutate: func(p *flowv1.FirmwareTaskDetails) {
				p.WaitingContext.Error = cutil.GetPtr(flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_LIMIT_EXCEEDED)
			},
			check: func(t *testing.T, got APIFirmwareTask) {
				assert.Equal(t, &APIFirmwareTaskWaitingContext{ActiveConflicts: []APITaskSummary{}, EarlierWaiting: []APITaskSummary{}, Error: cutil.GetPtr[APIFirmwareReadError]("LimitExceeded")}, got.WaitingContext)
			},
		},
		{
			// A completed empty scheduling read differs from missing context.
			name: "waiting context evaluated empty",
			mutate: func(p *flowv1.FirmwareTaskDetails) {
				p.WaitingContext = &flowv1.FirmwareTaskWaitingContext{}
			},
			check: func(t *testing.T, got APIFirmwareTask) {
				assert.Equal(t, &APIFirmwareTaskWaitingContext{ActiveConflicts: []APITaskSummary{}, EarlierWaiting: []APITaskSummary{}}, got.WaitingContext)
			},
		},
		{
			// Older services can omit waiting context; empty must not imply evaluated.
			name:   "waiting context unavailable",
			mutate: func(p *flowv1.FirmwareTaskDetails) { p.WaitingContext = nil },
			check: func(t *testing.T, got APIFirmwareTask) {
				assert.Equal(t, APITaskStatus("Pending"), got.Status)
				assert.Equal(t, &APIFirmwareTaskWaitingContext{ActiveConflicts: []APITaskSummary{}, EarlierWaiting: []APITaskSummary{}, Error: cutil.GetPtr[APIFirmwareReadError]("Unsupported")}, got.WaitingContext)
			},
		},
		{
			// An admitted task has no waiting context even though its public status is Pending.
			name: "admitted pending clears waiting context",
			mutate: func(p *flowv1.FirmwareTaskDetails) {
				p.Status = flowv1.TaskStatus_TASK_STATUS_PENDING
				// Leave the populated context as a positive control for the status gate.
				p.StartedAt = timestamppb.New(time.Unix(300, 0))
			},
			check: func(t *testing.T, got APIFirmwareTask) {
				assert.Equal(t, APITaskStatus("Pending"), got.Status)
				assert.Nil(t, got.WaitingContext)
				assert.Equal(t, time.Unix(300, 0).UTC(), *got.Started)
				assert.Equal(t, cutil.GetPtr(time.Unix(400, 0).UTC()), got.RequestedWindowStart)
				assert.Equal(t, cutil.GetPtr(time.Unix(500, 0).UTC()), got.RequestedWindowEnd)
			},
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			input := testFirmwareTask()
			if tc.mutate != nil {
				tc.mutate(input)
			}
			// Distinct stale bounds expose a partial reset when either bound is unavailable.
			got := APIFirmwareTask{
				WaitingContext: &APIFirmwareTaskWaitingContext{}, Targets: []APITaskTargetGroup{{Type: "stale"}},
				RequestedWindowStart: cutil.GetPtr(time.Unix(600, 0).UTC()),
				RequestedWindowEnd:   cutil.GetPtr(time.Unix(700, 0).UTC()),
			}

			got.FromProto(input)

			tc.check(t, got)
			encoded := assertFirmwareSchemaAndSDK[standard.FirmwareTask](t, schema, got)
			var sdk standard.FirmwareTask
			require.NoError(t, json.Unmarshal(encoded, &sdk))
			// Both keys stay present, including null and the minimum supported date.
			windowStart, hasWindowStart := sdk.GetRequestedWindowStartOk()
			assert.True(t, hasWindowStart)
			assert.Equal(t, got.RequestedWindowStart, windowStart)
			windowEnd, hasWindowEnd := sdk.GetRequestedWindowEndOk()
			assert.True(t, hasWindowEnd)
			assert.Equal(t, got.RequestedWindowEnd, windowEnd)
			_, hasTargets := sdk.GetTargetsOk()
			assert.Equal(t, got.Targets != nil, hasTargets, "an available empty selection differs from null")
			assert.NotContains(t, string(encoded), input.RackId.Id)
			for _, group := range input.GetTargets().GetGroups() {
				for _, id := range group.GetComponentIds() {
					assert.NotContains(t, string(encoded), id.GetId())
				}
			}
		})
	}
}

// TestFirmwareTask_UnmarshalJSON rejects malformed window values while keeping
// lenient SDK omission handling distinct from the response schema.
func TestFirmwareTask_UnmarshalJSON(t *testing.T) {
	schema := testComponentSchema(t, "FirmwareTask")
	var task APIFirmwareTask
	task.FromProto(testFirmwareTask())
	encoded := assertFirmwareSchemaAndSDK[standard.FirmwareTask](t, schema, task)

	cases := []struct {
		name            string
		mutate          func(map[string]any)
		wantDecodeError bool
	}{
		{
			// An integer would reintroduce the former Unix-second REST representation.
			name:            "legacy integer start",
			mutate:          func(v map[string]any) { v["requestedWindowStart"] = 400 },
			wantDecodeError: true,
		},
		{
			// A string alone is insufficient; the window must be a valid timestamp.
			name:            "malformed end date",
			mutate:          func(v map[string]any) { v["requestedWindowEnd"] = "not-a-time" },
			wantDecodeError: true,
		},
		{
			// The server emits this key even for null, while SDK decoding permits omission.
			name:   "missing required start",
			mutate: func(v map[string]any) { delete(v, "requestedWindowStart") },
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var payload map[string]any
			require.NoError(t, json.Unmarshal(encoded, &payload))
			tc.mutate(payload)
			require.Error(t, schema.Validate(payload))
			modified, err := json.Marshal(payload)
			require.NoError(t, err)

			var sdk standard.FirmwareTask
			err = json.Unmarshal(modified, &sdk)
			if tc.wantDecodeError {
				require.Error(t, err)
				return
			}
			require.NoError(t, err)
			_, hasWindowStart := sdk.GetRequestedWindowStartOk()
			assert.False(t, hasWindowStart)
		})
	}
}

// TestAPIFirmwareHostTarget_FromProto prevents legacy strings or future types
// from replacing the shared typed component identity while retaining the version.
func TestAPIFirmwareHostTarget_FromProto(t *testing.T) {
	cases := []struct {
		name  string
		input *corev1.ComponentHostFirmwareTarget
		want  APIFirmwareHostTarget
	}{
		// Typed drive references preserve exact model text and an explicitly empty version.
		{"typed drive", &corev1.ComponentHostFirmwareTarget{ComponentRef: &corev1.HostFirmwareComponentRef{Type: corev1.HostFirmwareComponentType_HOST_FIRMWARE_COMPONENT_TYPE_DRIVE, DriveModel: cutil.GetPtr("vendor drive")}, Version: cutil.GetPtr("")}, APIFirmwareHostTarget{Type: cutil.GetPtr(HostFirmwareComponentTypeDrive), DriveModel: cutil.GetPtr("vendor drive"), Version: cutil.GetPtr("")}},
		// The legacy spelling is deliberately plausible; parsing it would invent typed evidence.
		{"legacy spelling only", &corev1.ComponentHostFirmwareTarget{Component: cutil.GetPtr("bmc"), Version: cutil.GetPtr("1.2")}, APIFirmwareHostTarget{Version: cutil.GetPtr("1.2")}},
		// A future type cannot erase the separately supplied drive model or version.
		{"unknown type", &corev1.ComponentHostFirmwareTarget{ComponentRef: &corev1.HostFirmwareComponentRef{Type: corev1.HostFirmwareComponentType(99), DriveModel: cutil.GetPtr("future drive")}, Version: cutil.GetPtr("2.0")}, APIFirmwareHostTarget{DriveModel: cutil.GetPtr("future drive"), Version: cutil.GetPtr("2.0")}},
		// Reusing the receiver must not retain a previous target on absence.
		{"absent", nil, APIFirmwareHostTarget{}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got := APIFirmwareHostTarget{Type: cutil.GetPtr(HostFirmwareComponentType("BMC")), Version: cutil.GetPtr("stale")}
			got.FromProto(tc.input)
			assert.Equal(t, tc.want, got)
		})
	}
}

// TestAPIFirmwareTargetMetadata_FromProto keeps unknown request data unavailable
// instead of treating it as permission to use the updater's configured default.
func TestAPIFirmwareTargetMetadata_FromProto(t *testing.T) {
	cases := []struct {
		name  string
		input *flowv1.FirmwareTargetMetadata
		want  APIFirmwareTargetMetadata
	}{
		// A configured default is explicit intent; unrelated text is not display metadata.
		{"default", &flowv1.FirmwareTargetMetadata{Kind: flowv1.FirmwareTargetKind_FIRMWARE_TARGET_KIND_CONFIGURED_DEFAULT, Value: "secret"}, APIFirmwareTargetMetadata{Kind: "ConfiguredDefault"}},
		// Unknown kinds must not expose an unrecognized payload as a version or manifest ID.
		{"unknown", &flowv1.FirmwareTargetMetadata{Kind: flowv1.FirmwareTargetKind(99), Value: "secret"}, APIFirmwareTargetMetadata{Kind: "Unavailable"}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got := APIFirmwareTargetMetadata{Kind: "Version", Value: cutil.GetPtr("stale")}
			got.FromProto(tc.input)
			assert.Equal(t, tc.want, got)
		})
	}
}

// TestAPIFirmwareRequestedTargets_FromProto preserves the explicit selection form
// so an empty type collection cannot become a shared configured-default request.
func TestAPIFirmwareRequestedTargets_FromProto(t *testing.T) {
	cases := []struct {
		name  string
		input *flowv1.FirmwareRequestedTargets
		want  APIFirmwareRequestedTargets
	}{
		// A shared default is independent of task inventory membership.
		{"shared default", &flowv1.FirmwareRequestedTargets{Selection: &flowv1.FirmwareRequestedTargets_Shared{Shared: &flowv1.FirmwareTargetMetadata{Kind: flowv1.FirmwareTargetKind_FIRMWARE_TARGET_KIND_CONFIGURED_DEFAULT}}}, APIFirmwareRequestedTargets{Shared: &APIFirmwareTargetMetadata{Kind: "ConfiguredDefault"}}},
		// Explicitly empty type sections must remain an empty array, not null.
		{"empty by type", &flowv1.FirmwareRequestedTargets{Selection: &flowv1.FirmwareRequestedTargets_ByType{ByType: &flowv1.FirmwareTargetsByType{}}}, APIFirmwareRequestedTargets{ByType: []APIFirmwareTargetForType{}}},
	}
	schema := testComponentSchema(t, "FirmwareRequestedTargets")
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got := APIFirmwareRequestedTargets{Shared: &APIFirmwareTargetMetadata{Kind: "Unavailable"}, ByType: []APIFirmwareTargetForType{{Type: "stale"}}}
			got.FromProto(tc.input)

			assert.Equal(t, tc.want, got)
			encoded := assertFirmwareSchemaAndSDK[standard.FirmwareRequestedTargets](t, schema, got)
			var sdk standard.FirmwareRequestedTargets
			require.NoError(t, json.Unmarshal(encoded, &sdk))
			_, hasByType := sdk.GetByTypeOk()
			assert.Equal(t, got.ByType != nil, hasByType, "explicit empty type sections remain present")
		})
	}
}

// TestFirmwareOperations_UnmarshalJSON protects nullable fields, bare arrays,
// and unambiguous variants while allowing older SDK responses to omit fields.
func TestFirmwareOperations_UnmarshalJSON(t *testing.T) {
	schema := testComponentSchema(t, "FirmwareOperations")
	// Explicit null metadata is valid; its required keys distinguish it from omission.
	validPayload := `{"actions":[{"kind":"Current","current":{"target":null,"jobId":null,"started":null},"request":null,"job":null,"unresolved":null}],"actionsError":null,"tasks":[],"tasksError":null}`
	var validSDK standard.FirmwareOperations
	require.NoError(t, json.Unmarshal([]byte(validPayload), &validSDK))
	var validData any
	require.NoError(t, json.Unmarshal([]byte(validPayload), &validData))
	require.NoError(t, schema.Validate(validData))
	actionErr, hasActionError := validSDK.GetActionsErrorOk()
	taskErr, hasTaskError := validSDK.GetTasksErrorOk()
	assert.True(t, hasActionError, "explicit null action error remains present")
	assert.Nil(t, actionErr)
	assert.True(t, hasTaskError, "explicit null task error remains present")
	assert.Nil(t, taskErr)
	require.Len(t, validSDK.GetActions(), 1)
	validCurrent, hasCurrent := validSDK.Actions[0].GetCurrentOk()
	require.True(t, hasCurrent)
	require.NotNil(t, validCurrent)
	validTarget, hasTarget := validCurrent.GetTargetOk()
	assert.True(t, hasTarget, "explicit null target remains present")
	assert.Nil(t, validTarget)

	cases := []struct {
		name    string
		payload string
		check   func(*testing.T, standard.FirmwareOperations)
	}{
		// OpenAPI requires actionsError; omitting it leaves ActionsError unset in the SDK.
		{
			name:    "missing action error",
			payload: `{"actions":[],"tasks":[],"tasksError":null}`,
			check: func(t *testing.T, got standard.FirmwareOperations) {
				_, set := got.GetActionsErrorOk()
				assert.False(t, set)
			},
		},
		// OpenAPI requires tasksError; omitting it leaves TasksError unset in the SDK.
		{
			name:    "missing task error",
			payload: `{"actions":[],"actionsError":null,"tasks":[]}`,
			check: func(t *testing.T, got standard.FirmwareOperations) {
				_, set := got.GetTasksErrorOk()
				assert.False(t, set)
			},
		},
		// OpenAPI requires a non-null actions array while lenient SDK decoding yields nil.
		{
			name:    "null actions",
			payload: `{"actions":null,"actionsError":null,"tasks":[],"tasksError":null}`,
			check: func(t *testing.T, got standard.FirmwareOperations) {
				assert.Nil(t, got.GetActions())
			},
		},
		// OpenAPI requires a non-null tasks array while lenient SDK decoding yields nil.
		{
			name:    "null tasks",
			payload: `{"actions":[],"actionsError":null,"tasks":null,"tasksError":null}`,
			check: func(t *testing.T, got standard.FirmwareOperations) {
				assert.Nil(t, got.GetTasks())
			},
		},
		// OpenAPI requires target on FirmwareCurrentWork; omitting it leaves Target unset.
		{
			name:    "missing current target",
			payload: `{"actions":[{"kind":"Current","current":{"jobId":null,"started":null},"request":null,"job":null,"unresolved":null}],"actionsError":null,"tasks":[],"tasksError":null}`,
			check: func(t *testing.T, got standard.FirmwareOperations) {
				require.Len(t, got.GetActions(), 1)
				current, ok := got.Actions[0].GetCurrentOk()
				require.True(t, ok)
				require.NotNil(t, current)
				_, hasTarget := current.GetTargetOk()
				assert.False(t, hasTarget)
			},
		},
		// OpenAPI requires non-null error on FirmwareUnresolvedReference; null yields empty enum.
		{
			name:    "null unresolved error",
			payload: `{"actions":[{"kind":"Unresolved","current":null,"request":null,"job":null,"unresolved":{"kind":"FirmwareObject","jobId":"retained-job","error":null,"observed":null}}],"actionsError":null,"tasks":[],"tasksError":null}`,
			check: func(t *testing.T, got standard.FirmwareOperations) {
				require.Len(t, got.GetActions(), 1)
				unresolved, ok := got.Actions[0].GetUnresolvedOk()
				require.True(t, ok)
				require.NotNil(t, unresolved)
				assert.Empty(t, unresolved.GetError())
			},
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var data any
			require.NoError(t, json.Unmarshal([]byte(tc.payload), &data))
			require.Error(t, schema.Validate(data))

			var sdk standard.FirmwareOperations
			require.NoError(t, json.Unmarshal([]byte(tc.payload), &sdk))
			tc.check(t, sdk)
		})
	}

	// Variants must select one kind while retaining nullable keys and an empty byType.
	variantCases := []struct {
		name, empty, firstKey, firstValue, secondKey, secondValue, secondKind string
	}{
		// Each work record identifies one category; two independent records use two array entries.
		{"FirmwareAction", `{"kind":"Current","current":null,"request":null,"job":null,"unresolved":null}`, "current", `{"target":null,"jobId":null,"started":null}`, "request", `{"source":"HostReprovision","target":null,"requested":null,"initiator":null}`, "Request"},
		// Unknown leaf metadata still identifies a target kind without inventing another kind.
		{"FirmwareActionTarget", `{"host":null,"firmwareObject":null,"nvos":null}`, "host", `{"type":null,"driveModel":null,"version":null}`, "firmwareObject", `{"objectId":null}`, ""},
		// An empty type-specific collection counts as a selected form, distinct from shared input.
		{"FirmwareRequestedTargets", `{"shared":null,"byType":null}`, "shared", `{"kind":"ConfiguredDefault","value":null}`, "byType", `[]`, ""},
	}
	for _, tc := range variantCases {
		t.Run(tc.name, func(t *testing.T) {
			schema := testComponentSchema(t, tc.name)
			var object map[string]any
			var first, second any
			require.NoError(t, json.Unmarshal([]byte(tc.empty), &object))
			require.NoError(t, json.Unmarshal([]byte(tc.firstValue), &first))
			require.NoError(t, json.Unmarshal([]byte(tc.secondValue), &second))

			assert.Error(t, schema.Validate(object), "all-null variants have no selected kind")
			object[tc.firstKey] = first
			require.NoError(t, schema.Validate(object), "first payload is independently valid")
			object[tc.secondKey] = second
			assert.Error(t, schema.Validate(object), "multiple populated variants are ambiguous")
			object[tc.firstKey] = nil
			if tc.secondKind != "" {
				assert.Error(t, schema.Validate(object), "kind must match the populated payload")
				object["kind"] = tc.secondKind
			}
			require.NoError(t, schema.Validate(object), "second payload is independently valid")
		})
	}
	// Each action branch has its own discriminator rule; pin the less common
	// job/reference branches and require a recognized kind even with a valid payload.
	t.Run("action discriminator", func(t *testing.T) {
		actionSchema := testComponentSchema(t, "FirmwareAction")
		for _, tc := range []struct{ name, payload string }{
			// The kind must be present, not inferred from a current payload.
			{"missing kind", `{"current":{"target":null,"jobId":null,"started":null},"request":null,"job":null,"unresolved":null}`},
			// Future unrecognized kinds cannot reuse a known payload silently.
			{"unknown kind", `{"kind":"Future","current":{"target":null,"jobId":null,"started":null},"request":null,"job":null,"unresolved":null}`},
			// Job's branch must reject a valid unresolved payload.
			{"job kind with reference", `{"kind":"Job","current":null,"request":null,"job":null,"unresolved":{"kind":"FirmwareObject","jobId":"job","error":"ReadFailed","observed":null}}`},
			// Unresolved's branch must reject a valid job payload.
			{"reference kind with job", `{"kind":"Unresolved","current":null,"request":null,"job":{"kind":"FirmwareObject","jobId":"job","state":"Queued","observed":null},"unresolved":null}`},
		} {
			t.Run(tc.name, func(t *testing.T) {
				var data any
				require.NoError(t, json.Unmarshal([]byte(tc.payload), &data))
				assert.Error(t, actionSchema.Validate(data))
			})
		}
	})

}

// TestAPITrayFirmwareState_FromProto checks composition and public identities;
// the section tests above own inventory, action, and task conversion cases.
func TestAPITrayFirmwareState_FromProto(t *testing.T) {
	schema := testComponentSchema(t, "TrayFirmwareState")
	for _, tc := range []struct {
		name             string
		input            *flowv1.TrayFirmwareDetails
		wantID, wantRack *string
		wantType         string
	}{
		// An unmanaged member has no public ID; its internal rack UUID is not a fallback.
		{name: "unmanaged inventory", input: &flowv1.TrayFirmwareDetails{ComponentType: flowv1.ComponentType_COMPONENT_TYPE_NVSWITCH, RackId: &flowv1.UUID{Id: "11111111-2222-4333-8444-555555555555"}}, wantType: "NVSwitch"},
		// A retained external rack identity remains available independently of Core.
		{name: "managed inventory", input: &flowv1.TrayFirmwareDetails{ComponentId: cutil.GetPtr("shelf-01"), ComponentType: flowv1.ComponentType_COMPONENT_TYPE_POWERSHELF, RackExternalId: cutil.GetPtr("rack-01")}, wantID: cutil.GetPtr("shelf-01"), wantRack: cutil.GetPtr("rack-01"), wantType: "PowerShelf"},
		// A known rack-only kind must not widen the tray API enum.
		{name: "unsupported tray type", input: &flowv1.TrayFirmwareDetails{ComponentType: flowv1.ComponentType_COMPONENT_TYPE_CDU}, wantType: "Unknown"},
		// Reusing a receiver must not retain identities or invent successful reads.
		{name: "absent", wantType: "Unknown"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got := APITrayFirmwareState{ID: cutil.GetPtr("stale"), RackID: cutil.GetPtr("stale")}

			got.FromProto(tc.input)

			assert.Equal(t, tc.wantID, got.ID)
			assert.Equal(t, tc.wantRack, got.RackID)
			assert.Equal(t, tc.wantType, got.Type)
			assert.Equal(t, cutil.GetPtr[APIFirmwareReadError]("Unsupported"), got.Actual.Error)
			assert.Equal(t, cutil.GetPtr[APIFirmwareReadError]("Unsupported"), got.Desired.Error)
			assert.Equal(t, cutil.GetPtr[APIFirmwareReadError]("Unsupported"), got.Operations.TasksError)
			require.NotNil(t, got.Operations.ActionsError)
			assert.Equal(t, cutil.GetPtr[APIFirmwareReadError]("Unsupported"), got.Operations.ActionsError.Read)
			encoded := assertFirmwareSchemaAndSDK[standard.TrayFirmwareState](t, schema, got)
			assert.NotContains(t, string(encoded), "11111111-2222-4333-8444-555555555555")
		})
	}
}

// TestAPIFirmwareActionTarget_FromProto protects the REST compatibility filter
// for older Core responses without discarding target kinds or NVOS versions.
func TestAPIFirmwareActionTarget_FromProto(t *testing.T) {
	for _, tc := range []struct {
		name  string
		input *corev1.ComponentFirmwareWorkTarget
		want  APIFirmwareActionTarget
	}{
		{
			// The generic object branch must withhold locations independently of NVOS.
			name:  "object artifact location",
			input: &corev1.ComponentFirmwareWorkTarget{Target: &corev1.ComponentFirmwareWorkTarget_FirmwareObject{FirmwareObject: &corev1.ComponentFirmwareObjectTarget{ObjectId: cutil.GetPtr("https://user:secret@artifact/image")}}},
			want:  APIFirmwareActionTarget{FirmwareObject: &APIFirmwareObjectTarget{}},
		},
		{
			// NVOS object IDs use the same filter as generic firmware objects, but
			// omitting an unsafe ID must not erase the separately recorded version.
			name:  "NVOS artifact location",
			input: &corev1.ComponentFirmwareWorkTarget{Target: &corev1.ComponentFirmwareWorkTarget_Nvos{Nvos: &corev1.ComponentNvosFirmwareTarget{ObjectId: cutil.GetPtr("https://user:secret@artifact/image"), Version: cutil.GetPtr("24.10")}}},
			want:  APIFirmwareActionTarget{NVOS: &APIFirmwareNVOSTarget{Version: cutil.GetPtr("24.10")}},
		},
		{
			// Opaque IDs retain their bytes; percent-encoded text is not URL decoded.
			name:  "opaque object identity",
			input: &corev1.ComponentFirmwareWorkTarget{Target: &corev1.ComponentFirmwareWorkTarget_FirmwareObject{FirmwareObject: &corev1.ComponentFirmwareObjectTarget{ObjectId: cutil.GetPtr(" vendor-%2F-image ")}}},
			want:  APIFirmwareActionTarget{FirmwareObject: &APIFirmwareObjectTarget{ObjectID: cutil.GetPtr(" vendor-%2F-image ")}},
		},
		{
			// Legacy replies must use the strict ID policy rather than the version predicate.
			name:  "malformed quoted object identity",
			input: &corev1.ComponentFirmwareWorkTarget{Target: &corev1.ComponentFirmwareWorkTarget_FirmwareObject{FirmwareObject: &corev1.ComponentFirmwareObjectTarget{ObjectId: cutil.GetPtr(`"\ud800"`)}}},
			want:  APIFirmwareActionTarget{FirmwareObject: &APIFirmwareObjectTarget{}},
		},
		{
			// The separate NVOS branch must also use the stricter quoted-ID policy.
			name:  "malformed quoted NVOS identity",
			input: &corev1.ComponentFirmwareWorkTarget{Target: &corev1.ComponentFirmwareWorkTarget_Nvos{Nvos: &corev1.ComponentNvosFirmwareTarget{ObjectId: cutil.GetPtr(`"\ud800"`), Version: cutil.GetPtr("24.10")}}},
			want:  APIFirmwareActionTarget{NVOS: &APIFirmwareNVOSTarget{Version: cutil.GetPtr("24.10")}},
		},
		{
			// An explicit target without metadata remains distinct from no target.
			name:  "absent object ID",
			input: &corev1.ComponentFirmwareWorkTarget{Target: &corev1.ComponentFirmwareWorkTarget_FirmwareObject{FirmwareObject: &corev1.ComponentFirmwareObjectTarget{}}},
			want:  APIFirmwareActionTarget{FirmwareObject: &APIFirmwareObjectTarget{}},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var got APIFirmwareActionTarget

			got.FromProto(tc.input)

			assert.Equal(t, tc.want, got)
		})
	}
}

// TestTrayFirmwareState_UnmarshalJSON distinguishes an unknown identity
// from an unsupported field in both the published schema and generated client.
func TestTrayFirmwareState_UnmarshalJSON(t *testing.T) {
	var state APITrayFirmwareState
	state.FromProto(nil)
	schema := testComponentSchema(t, "TrayFirmwareState")
	encoded := assertFirmwareSchemaAndSDK[standard.TrayFirmwareState](t, schema, state)
	for _, field := range []string{
		"id",     // Unmanaged trays still advertise the nullable component identity.
		"rackId", // Missing rack membership must not erase the field's support.
	} {
		t.Run(field, func(t *testing.T) {
			var payload map[string]any
			require.NoError(t, json.Unmarshal(encoded, &payload))
			delete(payload, field)
			missing, err := json.Marshal(payload)
			require.NoError(t, err)

			var decoded standard.TrayFirmwareState
			require.NoError(t, json.Unmarshal(missing, &decoded))
			_, idSet := decoded.GetIdOk()
			_, rackSet := decoded.GetRackIdOk()
			assert.Equal(t, field != "id", idSet)
			assert.Equal(t, field != "rackId", rackSet)
			assert.Error(t, schema.Validate(payload))
		})
	}
}

// TestTrayAPIService_GetTrayFirmwareState verifies the generated request and
// response together, including an unavailable identity and successful empty work.
// It lives with the API model tests so routine API CI also exercises SDK transport.
func TestTrayAPIService_GetTrayFirmwareState(t *testing.T) {
	var calls atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		assert.Equal(t, http.MethodGet, r.Method)
		assert.Equal(t, "/v2/org/test-org/nico/tray/unit%2Flabel/firmware", r.URL.Path)
		assert.Equal(t, "siteId=550e8400-e29b-41d4-a716-446655440000", r.URL.RawQuery)
		body, err := io.ReadAll(r.Body)
		assert.NoError(t, err)
		assert.Empty(t, body)
		w.Header().Set("Content-Type", "application/json")
		_, err = io.WriteString(w, `{"id":null,"type":"NVSwitch","rackId":"rack-01","actual":{"source":null,"observed":null,"entries":[],"error":"NotLinked"},"desired":{"observed":null,"host":null,"comparisons":null,"error":"NotLinked"},"operations":{"actions":[],"actionsError":{"read":"NotLinked","stored":null,"rackContext":null,"backend":null},"tasks":[],"tasksError":null}}`)
		assert.NoError(t, err)
	}))
	t.Cleanup(server.Close)
	cfg := standard.NewConfiguration()
	cfg.Servers = standard.ServerConfigurations{{URL: server.URL}}

	got, response, err := standard.NewAPIClient(cfg).TrayAPI.GetTrayFirmwareState(t.Context(), "test-org", "unit%2Flabel").SiteId("550e8400-e29b-41d4-a716-446655440000").Execute()

	require.NoError(t, err)
	require.NotNil(t, response)
	assert.Equal(t, http.StatusOK, response.StatusCode)
	assert.EqualValues(t, 1, calls.Load())
	require.NotNil(t, got)
	assert.Nil(t, got.Id.Get())
	assert.True(t, got.Id.IsSet(), "unavailable identity must be explicitly null")
	assert.Equal(t, "rack-01", got.GetRackId())
	assert.NotNil(t, got.Actual.Entries)
	assert.Empty(t, got.Actual.Entries)
	assert.NotNil(t, got.Operations.Actions)
	assert.Empty(t, got.Operations.Actions)
	assert.NotNil(t, got.Operations.Tasks)
	assert.Empty(t, got.Operations.Tasks)
}
