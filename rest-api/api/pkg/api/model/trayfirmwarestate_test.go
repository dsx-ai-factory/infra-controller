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
				Source:   cutil.GetPtr[APIFirmwareSource]("EffectiveHostConfiguration"),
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
			want: `{"source":"EffectiveHostConfiguration","observed":null,"host":{"vendor":"dell","model":"PowerEdge R750","entries":[{"type":"BMC","driveModel":null,"version":"24.10.01"},{"type":"Drive","driveModel":"Vendor Model","version":"1.2-long"},{"type":"Drive","driveModel":"Other Model","version":"2.3"},{"type":"Cx8","driveModel":null,"version":"40.1"}]},"comparisons":null,"error":null}`,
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
			want: `{"source":null,"observed":null,"host":{"vendor":"dell","model":"PowerEdge R750","entries":[{"type":null,"driveModel":null,"version":"1.0"},{"type":null,"driveModel":null,"version":"2.0"},{"type":null,"driveModel":null,"version":"3.0"}]},"comparisons":null,"error":null}`,
		},
		{
			// A catalog match with no defaults is different from missing configuration.
			name: "empty matched host defaults", input: testFirmwareDesired(&corev1.ComponentFirmwareExpected{Result: &corev1.ComponentFirmwareExpected_Host{Host: &corev1.ComponentHostFirmwareExpectations{Vendor: "dell", Model: "PowerEdge R750"}}}),
			want: `{"source":null,"observed":null,"host":{"vendor":"dell","model":"PowerEdge R750","entries":[]},"comparisons":null,"error":null}`,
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
			want: `{"source":"RMS","observed":"2026-11-30T18:00:02Z","host":null,"comparisons":[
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
			want: `{"source":"RMS","observed":"2026-11-30T18:00:02Z","host":null,"comparisons":[],"error":null}`,
		},
		{
			// A missing manifest must not become an empty successful comparison or expose its URL.
			name: "manifest unavailable", input: testFirmwareDesired(&corev1.ComponentFirmwareExpected{ObservedAt: timestamppb.Now(), Source: cutil.GetPtr(corev1.ComponentFirmwareSource_COMPONENT_FIRMWARE_SOURCE_RMS), Result: &corev1.ComponentFirmwareExpected_Error{Error: &corev1.ComponentFirmwareError{Code: corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_MANIFEST_UNAVAILABLE, Message: "https://user:secret@manifest"}}}),
			want: `{"source":"RMS","observed":null,"host":null,"comparisons":null,"error":"ManifestUnavailable"}`,
		},
		{
			// A known dependency failure keeps its category on the independent desired path.
			name: "Flow not configured", input: &flowv1.FirmwareDesiredDetails{Result: &flowv1.FirmwareDesiredDetails_Error{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_NOT_CONFIGURED}},
			want: `{"source":null,"observed":null,"host":null,"comparisons":null,"error":"NotConfigured"}`,
		},
		{
			// Unknown Flow failures stay categorized even before Core was contacted.
			name: "unrecognized Flow error", input: &flowv1.FirmwareDesiredDetails{Result: &flowv1.FirmwareDesiredDetails_Error{Error: 99}},
			want: `{"source":null,"observed":null,"host":null,"comparisons":null,"error":"InvalidResponse"}`,
		},
		{
			// An omitted expectation section stays unavailable and clears prior evidence.
			name: "missing section", want: `{"source":null,"observed":null,"host":null,"comparisons":null,"error":"Unsupported"}`,
		},
		{
			// An empty wire envelope has no evidence, even though the section is present.
			name: "empty Flow wrapper", input: &flowv1.FirmwareDesiredDetails{},
			want: `{"source":null,"observed":null,"host":null,"comparisons":null,"error":"Unsupported"}`,
		},
		{
			// A present Core wrapper without its result is still unsupported evidence.
			name: "missing nested result", input: testFirmwareDesired(&corev1.ComponentFirmwareExpected{}),
			want: `{"source":null,"observed":null,"host":null,"comparisons":null,"error":"Unsupported"}`,
		},
	}
	schema := testComponentSchema(t, "ExpectedFirmware")
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			// Seed both alternatives and their scalars so any partial reset is visible.
			got := APIExpectedFirmware{
				Source:      cutil.GetPtr[APIFirmwareSource]("Redfish"),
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

// TestFirmwareObservation_UnmarshalJSON checks the schema and generated decoder
// reject malformed evidence, while required nulls retain SDK presence information.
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
	}{
		// Required lookup identity and version must not silently become unsupported fields.
		{"missing inventory identity", func(v map[string]any) { delete(v["entries"].([]any)[0].(map[string]any), "inventoryId") }, "required property inventoryId"},
		// Reported identity has its own required key, separate from the lookup identity.
		{"missing reported identity", func(v map[string]any) {
			delete(v["entries"].([]any)[0].(map[string]any)["component"].(map[string]any), "id")
		}, "required property id"},
		{"missing version", func(v map[string]any) {
			delete(v["entries"].([]any)[0].(map[string]any)["component"].(map[string]any), "version")
		}, "required property version"},
		// A missing error key would erase the difference between success and unsupported evidence.
		{"missing collection error", func(v map[string]any) { delete(v, "error") }, "required property error"},
		// Inventory always has an array, even when a reader cannot return any members.
		{"null entries", func(v map[string]any) { v["entries"] = nil }, "required property entries"},
		// Source is a bounded wire enum, unlike the open component metadata strings.
		{"unknown source", func(v map[string]any) { v["source"] = "FutureReader" }, "FirmwareSource"},
		// Format assertions must reject a string that is not a receipt timestamp.
		{"invalid observed", func(v map[string]any) { v["observed"] = "not-a-time" }, "parsing time"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var payload map[string]any
			require.NoError(t, json.Unmarshal(encoded, &payload))
			tc.mutate(payload)
			invalid, err := json.Marshal(payload)
			require.NoError(t, err)

			var value standard.FirmwareObservation
			err = json.Unmarshal(invalid, &value)

			require.ErrorContains(t, err, tc.wantError)
			require.Error(t, schema.Validate(payload))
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
		// Nullable does not make the JSON key optional.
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
				require.ErrorContains(t, err, "required property comparisons")
				require.Error(t, schema.Validate(payload))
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
		name, payload, errorText string
	}{
		// A null type is supported for older producers, but its key is required.
		{"missing type", `{"driveModel":null,"version":"1.0"}`, "required property type"},
		// A missing drive-model key must not look like a supported but absent identity.
		{"missing drive model", `{"type":null,"version":"1.0"}`, "required property driveModel"},
		// Configured defaults always have a version; installed metadata may omit it.
		{"null version", `{"type":null,"driveModel":null,"version":null}`, "required property version"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var decoded standard.ExpectedHostFirmwareComponent
			require.ErrorContains(t, json.Unmarshal([]byte(tc.payload), &decoded), tc.errorText)
			var data any
			require.NoError(t, json.Unmarshal([]byte(tc.payload), &data))
			require.Error(t, schema.Validate(data))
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
