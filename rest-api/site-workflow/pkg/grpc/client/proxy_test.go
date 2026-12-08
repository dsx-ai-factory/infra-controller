// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package client

import (
	"context"
	"errors"
	"testing"

	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	flowv1 "github.com/NVIDIA/infra-controller/rest-api/proto/flow/gen/v1"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"google.golang.org/grpc"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/reflect/protodesc"
	"google.golang.org/protobuf/reflect/protoreflect"
	"google.golang.org/protobuf/reflect/protoregistry"
	"google.golang.org/protobuf/types/descriptorpb"
	"google.golang.org/protobuf/types/dynamicpb"
)

// fakeProxyConn implements grpc.ClientConnInterface for transcoder tests. It
// records the invoked method and populates the first scalar string field of the
// reply so the response-encoding path runs without a real server.
type fakeProxyConn struct {
	lastMethod  string
	lastRequest proto.Message
	setValue    string
	replyBytes  []byte
	// A newer Site Agent may know enum names absent from REST's descriptors.
	replyDescriptor protoreflect.MessageDescriptor
}

func (f *fakeProxyConn) Invoke(_ context.Context, method string, request, reply any, _ ...grpc.CallOption) error {
	f.lastMethod = method
	message, ok := request.(proto.Message)
	if ok {
		f.lastRequest = proto.Clone(message)
	}
	msg, ok := reply.(proto.Message)
	if !ok {
		return errors.New("reply is not a proto.Message")
	}
	if f.replyDescriptor != nil {
		*msg.(*dynamicpb.Message) = *dynamicpb.NewMessage(f.replyDescriptor)
	}
	if f.replyBytes != nil {
		return proto.Unmarshal(f.replyBytes, msg)
	}
	pm := msg.ProtoReflect()
	fields := pm.Descriptor().Fields()
	for i := range fields.Len() {
		fd := fields.Get(i)
		if fd.Kind() == protoreflect.StringKind && fd.Cardinality() != protoreflect.Repeated {
			pm.Set(fd, protoreflect.ValueOfString(f.setValue))
			break
		}
	}
	return nil
}

func (f *fakeProxyConn) NewStream(context.Context, *grpc.StreamDesc, string, ...grpc.CallOption) (grpc.ClientStream, error) {
	return nil, errors.New("streaming not supported")
}

// proxyBackendCases covers both proxied services with one method that exists on
// both and one that is specific to the backend, so a backend wired to the wrong
// descriptor set fails here rather than at runtime on site.
var proxyBackendCases = []struct {
	name          string
	backend       grpcproxy.Backend
	qualified     string
	qualifiedName string
}{
	{
		name:          "core",
		backend:       grpcproxy.Core,
		qualified:     "/forge.Forge/CreateCredential",
		qualifiedName: "CreateCredential",
	},
	{
		name:          "flow",
		backend:       grpcproxy.Flow,
		qualified:     "/v1.Flow/CreateOperationRun",
		qualifiedName: "CreateOperationRun",
	},
}

func TestResolveProxyMethod(t *testing.T) {
	for _, tc := range proxyBackendCases {
		t.Run(tc.name+" resolves a bare method", func(t *testing.T) {
			md, err := resolveProxyMethod(tc.backend, "Version")
			require.NoError(t, err)
			assert.Equal(t, "Version", string(md.Name()))
		})

		t.Run(tc.name+" resolves a fully qualified method", func(t *testing.T) {
			md, err := resolveProxyMethod(tc.backend, tc.qualified)
			require.NoError(t, err)
			assert.Equal(t, tc.qualifiedName, string(md.Name()))
		})

		t.Run(tc.name+" rejects an unknown method", func(t *testing.T) {
			_, err := resolveProxyMethod(tc.backend, "DefinitelyNotARealMethod")
			require.Error(t, err)
			assert.ErrorIs(t, err, ErrUnknownProxyMethod)
		})
	}
}

func TestInvokeProxyJSONConn(t *testing.T) {
	t.Run("Flow condition enums survive newer Site Agent descriptors", func(t *testing.T) {
		file := protodesc.ToFileDescriptorProto((&flowv1.EventRule{}).ProtoReflect().Descriptor().ParentFile())
		futureNames := map[string]string{
			"EventResourceType": "EVENT_RESOURCE_TYPE_FUTURE",
			"EventRuleSeverity": "EVENT_RULE_SEVERITY_FUTURE",
			"ComponentType":     "COMPONENT_TYPE_FUTURE",
		}
		for _, enum := range file.EnumType {
			name, ok := futureNames[enum.GetName()]
			if ok {
				enum.Value = append(enum.Value, &descriptorpb.EnumValueDescriptorProto{Name: proto.String(name), Number: proto.Int32(999)})
			}
		}
		newer, err := protodesc.NewFile(file, protoregistry.GlobalFiles)
		require.NoError(t, err)
		for enum, name := range futureNames {
			require.Equal(t, name, string(newer.Enums().ByName(protoreflect.Name(enum)).Values().ByNumber(999).Name()))
		}

		for _, tc := range []struct {
			name      string
			condition *flowv1.EventRuleActionCondition
		}{
			{
				name: "only unrecognized values",
				condition: &flowv1.EventRuleActionCondition{
					ResourceKinds:  []flowv1.EventResourceType{999},
					Severities:     []flowv1.EventRuleSeverity{999},
					ComponentTypes: []flowv1.ComponentType{999},
				},
			},
			{
				name: "known and unrecognized values retain order",
				condition: &flowv1.EventRuleActionCondition{
					ResourceKinds:  []flowv1.EventResourceType{flowv1.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT, 999},
					Severities:     []flowv1.EventRuleSeverity{999, flowv1.EventRuleSeverity_EVENT_RULE_SEVERITY_CRITICAL},
					ComponentTypes: []flowv1.ComponentType{flowv1.ComponentType_COMPONENT_TYPE_COMPUTE, 999},
				},
			},
		} {
			t.Run(tc.name, func(t *testing.T) {
				reply := &flowv1.ListEventRulesResponse{Rules: []*flowv1.EventRule{{
					Id:   &flowv1.UUID{Id: "550e8400-e29b-41d4-a716-446655440000"},
					Name: "Future condition", EventType: "hardware.leak.detected",
					Actions: []*flowv1.EventRuleAction{{Name: "record", Condition: tc.condition, Spec: &flowv1.EventRuleAction_Noop{Noop: &flowv1.EventRuleNoopAction{}}}},
				}}}
				binaryReply, err := proto.Marshal(reply)
				require.NoError(t, err)
				conn := &fakeProxyConn{replyBytes: binaryReply, replyDescriptor: newer.Messages().ByName("ListEventRulesResponse")}
				response, err := invokeProxyJSONConn(t.Context(), conn, grpcproxy.Flow, "QueryEventRules", nil)
				require.NoError(t, err)

				// REST's older decoder must receive every value, including those
				// the newer Agent would otherwise serialize using unknown names.
				var decoded flowv1.ListEventRulesResponse
				err = (protojson.UnmarshalOptions{DiscardUnknown: true}).Unmarshal(response, &decoded)
				require.NoError(t, err)
				require.True(t, proto.Equal(reply, &decoded), "condition values were lost: %s", response)
			})
		}
	})

	// REST decodes the dynamic proxy's JSON using its own generated Flow bindings.
	// Exercise that boundary so missing descriptors cannot silently discard external
	// identities, their availability, or the imported Core observation.
	for _, tc := range []struct {
		name            string
		externalRackID  *string
		externalTargets *flowv1.PowerTaskExternalTargets
	}{
		{
			// Identical ID text across component types must retain both typed identities.
			name:           "populated typed targets",
			externalRackID: proto.String("rack-123"),
			externalTargets: &flowv1.PowerTaskExternalTargets{
				RackId: "rack-123",
				Targets: []*flowv1.ExternalRef{
					{Type: flowv1.ComponentType_COMPONENT_TYPE_COMPUTE, Id: "component-123"},
					{Type: flowv1.ComponentType_COMPONENT_TYPE_NVSWITCH, Id: "component-123"},
				},
			},
		},
		{
			// Omission means the service or proxy did not supply external identities.
			name: "absent external target support",
		},
		{
			// Successful empty selection must remain distinguishable from omission.
			name:            "present empty selection",
			externalRackID:  proto.String("rack-123"),
			externalTargets: &flowv1.PowerTaskExternalTargets{RackId: "rack-123"},
		},
		{
			// A failed lookup must not become a successful empty selection in JSON.
			name:           "explicit external target failure",
			externalRackID: proto.String("rack-123"),
			externalTargets: &flowv1.PowerTaskExternalTargets{
				Error: flowv1.PowerDetailsReadError_POWER_DETAILS_READ_ERROR_NOT_LINKED.Enum(),
			},
		},
	} {
		t.Run("flow power details "+tc.name, func(t *testing.T) {
			reply := &flowv1.GetTrayPowerDetailsResponse{
				Details: &flowv1.TrayPowerDetails{
					ComponentId:    proto.String("component-123"),
					RackExternalId: tc.externalRackID,
					Actual: &flowv1.PowerActualDetails{Result: &flowv1.PowerActualDetails_Value{
						Value: &corev1.ComponentPowerObservation{Outcome: &corev1.ComponentPowerObservation_State{
							State: corev1.ComponentPowerState_COMPONENT_POWER_STATE_ON,
						}},
					}},
					Operations: &flowv1.PowerOperations{
						Actions: &flowv1.PowerActionDetails{Result: &flowv1.PowerActionDetails_Error{
							Error: flowv1.PowerDetailsReadError_POWER_DETAILS_READ_ERROR_UNSUPPORTED,
						}},
						Tasks: &flowv1.PowerTaskDetailsList{Entries: []*flowv1.PowerTaskDetails{
							{ExternalTargets: tc.externalTargets},
						}},
					},
				},
			}
			binaryReply, err := proto.Marshal(reply)
			require.NoError(t, err)
			conn := &fakeProxyConn{replyBytes: binaryReply}

			response, err := invokeProxyJSONConn(t.Context(), conn, grpcproxy.Flow, "GetTrayPowerDetails", []byte(`{"id":"aa:bb:cc:dd:ee:ff"}`))

			require.NoError(t, err)
			assert.Equal(t, "/v1.Flow/GetTrayPowerDetails", conn.lastMethod)
			require.NotNil(t, conn.lastRequest)
			request := conn.lastRequest.ProtoReflect()
			assert.Equal(t, "aa:bb:cc:dd:ee:ff", request.Get(request.Descriptor().Fields().ByName("id")).String())

			// A renamed JSON key can round-trip unnoticed when both bindings change.
			assert.NotContains(t, string(response), `"internalComponentId"`)
			assert.NotContains(t, string(response), `"flowComponentId"`)
			assert.Contains(t, string(response), `"componentId"`)
			if tc.externalRackID != nil {
				assert.Contains(t, string(response), `"rackExternalId"`)
			}

			// Match the generated type and decode options used by REST's Flow proxy.
			var decoded flowv1.GetTrayPowerDetailsResponse
			err = (protojson.UnmarshalOptions{DiscardUnknown: true}).Unmarshal(response, &decoded)
			require.NoError(t, err)
			assert.True(t, proto.Equal(reply, &decoded), "proxy response = %s; want %s", decoded.String(), reply.String())
		})
	}

	t.Run("firmware details preserve Core evidence and task target presence", func(t *testing.T) {
		// A legacy entry proves omission while Cx8 and a drive exercise both new
		// references through the proxy's compiled descriptors and JSON encoding.
		hostDefaults := &corev1.ComponentHostFirmwareExpectations{Vendor: "vendor", Entries: []*corev1.ComponentHostFirmwareExpectation{
			{Component: "BIOS", Version: "expected"},
			{Component: "cx8", Version: "cx8-default", ComponentRef: &corev1.HostFirmwareComponentRef{Type: corev1.HostFirmwareComponentType_HOST_FIRMWARE_COMPONENT_TYPE_CX8}},
		}}
		stored := &corev1.ComponentStoredFirmwareActions{Current: []*corev1.ComponentCurrentFirmwareWork{{
			Target: &corev1.ComponentFirmwareWorkTarget{Target: &corev1.ComponentFirmwareWorkTarget_Host{Host: &corev1.ComponentHostFirmwareTarget{
				Component: proto.String("drive-ACME Disk"), Version: proto.String("drive-target"),
				ComponentRef: &corev1.HostFirmwareComponentRef{Type: corev1.HostFirmwareComponentType_HOST_FIRMWARE_COMPONENT_TYPE_DRIVE, DriveModel: proto.String("ACME Disk")},
			}}},
		}}}
		reply := &flowv1.GetTrayFirmwareDetailsResponse{Details: &flowv1.TrayFirmwareDetails{
			ComponentId: proto.String("inventory-compute"), RackExternalId: proto.String("inventory-rack"),
			Actual:  &flowv1.FirmwareActualDetails{Result: &flowv1.FirmwareActualDetails_Value{Value: &corev1.ComponentFirmwareInstalled{Result: &corev1.ComponentFirmwareInstalled_Inventory{Inventory: &corev1.ComponentFirmwareInventory{}}}}},
			Desired: &flowv1.FirmwareDesiredDetails{Result: &flowv1.FirmwareDesiredDetails_Value{Value: &corev1.ComponentFirmwareExpected{Result: &corev1.ComponentFirmwareExpected_Host{Host: hostDefaults}}}},
			Operations: &flowv1.FirmwareOperations{Actions: &flowv1.FirmwareActionDetails{Result: &flowv1.FirmwareActionDetails_Value{Value: &corev1.ComponentFirmwareActions{Stored: stored, Backend: &corev1.ComponentFirmwareBackendWork{}}}}, Tasks: &flowv1.FirmwareTaskDetailsList{Entries: []*flowv1.FirmwareTaskDetails{{
				RequestedTargets: &flowv1.FirmwareRequestedTargets{Selection: &flowv1.FirmwareRequestedTargets_Shared{Shared: &flowv1.FirmwareTargetMetadata{Kind: flowv1.FirmwareTargetKind_FIRMWARE_TARGET_KIND_CONFIGURED_DEFAULT}}},
				WaitingContext:   &flowv1.FirmwareTaskWaitingContext{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_LIMIT_EXCEEDED.Enum()},
				ExternalTargets:  &flowv1.FirmwareTaskExternalTargets{RackId: "inventory-rack"},
			}}}},
		}}
		binaryReply, err := proto.Marshal(reply)
		require.NoError(t, err)
		conn := &fakeProxyConn{replyBytes: binaryReply}

		response, err := invokeProxyJSONConn(t.Context(), conn, grpcproxy.Flow, "GetTrayFirmwareDetails", []byte(`{"id":"inventory-compute"}`))

		require.NoError(t, err)
		require.Equal(t, "/v1.Flow/GetTrayFirmwareDetails", conn.lastMethod)
		descriptor := conn.lastRequest.ProtoReflect()
		require.Equal(t, "inventory-compute", descriptor.Get(descriptor.Descriptor().Fields().ByName("id")).String())
		require.Contains(t, string(response), `"componentId"`)
		require.Contains(t, string(response), `"rackExternalId"`)
		// Literal names protect the JSON contract even if both generated ends drift.
		require.Contains(t, string(response), `"componentRef"`)
		require.Contains(t, string(response), `"driveModel"`)
		require.Contains(t, string(response), `"ACME Disk"`)
		var decoded flowv1.GetTrayFirmwareDetailsResponse
		err = (protojson.UnmarshalOptions{DiscardUnknown: true}).Unmarshal(response, &decoded)
		require.NoError(t, err)
		require.True(t, proto.Equal(reply, &decoded), "firmware fields disappeared across generated proxy descriptors")
	})

	for _, tc := range proxyBackendCases {
		t.Run(tc.name+" round trips request and response", func(t *testing.T) {
			conn := &fakeProxyConn{setValue: "proxy-test-value"}
			respJSON, err := invokeProxyJSONConn(context.Background(), conn, tc.backend, "Version", nil)
			require.NoError(t, err)
			assert.Equal(t, "/"+tc.backend.ServiceName+"/Version", conn.lastMethod)
			assert.Contains(t, string(respJSON), "proxy-test-value")
		})

		t.Run(tc.name+" rejects unknown method before dialing", func(t *testing.T) {
			conn := &fakeProxyConn{}
			_, err := invokeProxyJSONConn(context.Background(), conn, tc.backend, "NopeNotReal", nil)
			require.Error(t, err)
			assert.ErrorIs(t, err, ErrUnknownProxyMethod)
			assert.Empty(t, conn.lastMethod, "transport must not be invoked for an unknown method")
		})
	}

	t.Run("core preserves known capability names and unknown values", func(t *testing.T) {
		binaryReply, err := proto.Marshal(&corev1.BuildInfo{
			Capabilities: []corev1.BuildCapability{
				corev1.BuildCapability_BUILD_CAPABILITY_VPC_SLAAC,
				corev1.BuildCapability_BUILD_CAPABILITY_REPLACE_SKU_COMPONENTS,
				corev1.BuildCapability(32767),
			},
		})
		require.NoError(t, err)

		conn := &fakeProxyConn{replyBytes: binaryReply}
		respJSON, err := invokeProxyJSONConn(context.Background(), conn, grpcproxy.Core, "Version", nil)
		require.NoError(t, err)
		assert.Equal(t, "/forge.Forge/Version", conn.lastMethod)
		assert.JSONEq(t, `{"capabilities":["BUILD_CAPABILITY_VPC_SLAAC","BUILD_CAPABILITY_REPLACE_SKU_COMPONENTS",32767]}`, string(respJSON))
	})
}

func TestProxyMethodName(t *testing.T) {
	for _, tc := range proxyBackendCases {
		t.Run(tc.name, func(t *testing.T) {
			assert.Equal(t, tc.qualifiedName, proxyMethodName(tc.qualified))
			assert.Equal(t, tc.qualifiedName, proxyMethodName(tc.qualifiedName))
			assert.Equal(t, tc.qualified, proxyFullMethod(tc.backend, tc.qualifiedName))
			assert.Equal(t, "/"+tc.backend.ServiceName+"/Version", proxyFullMethod(tc.backend, "Version"))
		})
	}
}
