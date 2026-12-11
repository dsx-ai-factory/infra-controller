// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package service

import (
	"context"
	"encoding/base64"
	"testing"

	"github.com/google/uuid"
	"github.com/stretchr/testify/require"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/proto"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/firmwareauth"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/operation"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/secret"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/operations"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/devicetypes"
	pb "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/proto/v1"
)

func TestUpgradeFirmwareEncryptsAuthenticationDataBeforeSubmittingTask(t *testing.T) {
	cipher := newServiceTestCipher(t)
	manager := &firmwareTaskManager{}
	server := &FlowServerImpl{taskManager: manager, dataCipher: cipher}
	authenticationData := perComponentServiceAuthenticationData(
		proto.String("compute-token"), nil, nil,
	)
	_, err := server.UpgradeFirmware(
		context.Background(),
		&pb.UpgradeFirmwareRequest{
			TargetSpec: &pb.OperationTargetSpec{
				Targets: &pb.OperationTargetSpec_Components{
					Components: &pb.ComponentTargets{
						Targets: []*pb.ComponentTarget{
							{
								Identifier: &pb.ComponentTarget_Id{
									Id: &pb.UUID{Id: uuid.NewString()},
								},
							},
						},
					},
				},
			},
			AuthenticationData:   authenticationData,
			OverrideVersionCheck: true,
		},
	)

	require.NoError(t, err)
	require.NotNil(t, manager.request)
	require.NotContains(t, string(manager.request.Operation.Info), "compute-token")

	var info operations.FirmwareControlTaskInfo
	require.NoError(t, info.Unmarshal(manager.request.Operation.Info))
	require.True(t, info.OverrideVersionCheck)
	require.Empty(t, info.TargetVersion)
	got, err := firmwareauth.DecryptFor(
		cipher,
		info.AuthenticationData,
		devicetypes.ComponentTypeCompute,
	)
	require.NoError(t, err)
	require.Equal(t, "compute-token", got)
}

func TestUpgradeFirmwareAuthenticationDataStatusCodes(t *testing.T) {
	tests := []struct {
		name               string
		cipher             *secret.Cipher
		authenticationData *pb.FirmwareAuthenticationData
		subTargets         []string
		wantCode           codes.Code
		wantSubmitted      bool
	}{
		{
			name:          "missing cipher without authentication",
			wantCode:      codes.OK,
			wantSubmitted: true,
		},
		{
			name:               "invalid input",
			cipher:             newServiceTestCipher(t),
			authenticationData: &pb.FirmwareAuthenticationData{},
			wantCode:           codes.InvalidArgument,
		},
		{
			name:               "missing cipher",
			authenticationData: sharedServiceAuthenticationData("token"),
			wantCode:           codes.FailedPrecondition,
		},
		{
			name:               "authentication with dpu-only subtargets",
			cipher:             newServiceTestCipher(t),
			authenticationData: sharedServiceAuthenticationData("token"),
			subTargets:         []string{"dpu"},
			wantCode:           codes.InvalidArgument,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			manager := &firmwareTaskManager{}
			server := &FlowServerImpl{
				taskManager: manager,
				dataCipher:  tt.cipher,
			}
			_, err := server.UpgradeFirmware(
				context.Background(),
				&pb.UpgradeFirmwareRequest{
					SubTargets: tt.subTargets,
					TargetSpec: &pb.OperationTargetSpec{
						Targets: &pb.OperationTargetSpec_Components{
							Components: &pb.ComponentTargets{
								Targets: []*pb.ComponentTarget{
									{
										Identifier: &pb.ComponentTarget_Id{
											Id: &pb.UUID{Id: uuid.NewString()},
										},
									},
								},
							},
						},
					},
					AuthenticationData: tt.authenticationData,
				},
			)
			require.Equal(t, tt.wantCode, status.Code(err))
			require.Equal(t, tt.wantSubmitted, manager.request != nil)
		})
	}
}

type firmwareTaskManager struct {
	request *operation.Request
}

func (*firmwareTaskManager) Start(context.Context) error { return nil }
func (*firmwareTaskManager) Stop(context.Context)        {}
func (m *firmwareTaskManager) SubmitTask(
	_ context.Context,
	req *operation.Request,
) ([]uuid.UUID, error) {
	m.request = req
	return []uuid.UUID{uuid.New()}, nil
}
func (*firmwareTaskManager) CancelTask(context.Context, uuid.UUID) error { return nil }

func newServiceTestCipher(t *testing.T) *secret.Cipher {
	t.Helper()

	key := make([]byte, 32)
	cipher, err := secret.NewCipher(base64.StdEncoding.EncodeToString(key))
	require.NoError(t, err)
	return cipher
}

func sharedServiceAuthenticationData(
	value string,
) *pb.FirmwareAuthenticationData {
	return &pb.FirmwareAuthenticationData{
		Value: &pb.FirmwareAuthenticationData_Shared{Shared: value},
	}
}

func perComponentServiceAuthenticationData(
	compute, nvswitch, powershelf *string,
) *pb.FirmwareAuthenticationData {
	return &pb.FirmwareAuthenticationData{
		Value: &pb.FirmwareAuthenticationData_PerComponent{
			PerComponent: &pb.PerComponentFirmwareAuthenticationData{
				Compute:    compute,
				Nvswitch:   nvswitch,
				Powershelf: powershelf,
			},
		},
	}
}

func TestFlowServerImpl_UpgradeFirmwareDeviceCredentials(t *testing.T) {
	credentials := &pb.DeviceCredentialOverrides{Bmc: &pb.DeviceLogin{Username: "operator", Password: "device-secret"}}
	for _, tc := range []struct {
		name       string
		direct     bool
		subTargets []string
		code       codes.Code
		reusePower bool
	}{
		{"encrypted submission", true, nil, codes.OK, false},
		{"same-tray power credentials use their own authenticated purpose", true, nil, codes.OK, true},
		{"routing required", false, nil, codes.InvalidArgument, false},
		{"mixed DPU rejected", true, []string{"bmc", "dpu"}, codes.InvalidArgument, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			cipher := newServiceTestCipher(t)
			manager := &firmwareTaskManager{}
			server := &FlowServerImpl{taskManager: manager, dataCipher: cipher}
			_, err := server.UpgradeFirmware(context.Background(), &pb.UpgradeFirmwareRequest{
				TargetSpec:             &pb.OperationTargetSpec{Targets: &pb.OperationTargetSpec_Components{Components: &pb.ComponentTargets{Targets: []*pb.ComponentTarget{{Identifier: &pb.ComponentTarget_Id{Id: &pb.UUID{Id: uuid.NewString()}}}}}}},
				OverrideReadinessCheck: tc.direct, SubTargets: tc.subTargets, DeviceCredentialOverrides: credentials,
				ReuseCredentialsForTargetPower: tc.reusePower,
			})
			require.Equal(t, tc.code, status.Code(err))
			if tc.code != codes.OK {
				require.Nil(t, manager.request)
				return
			}
			require.NotContains(t, string(manager.request.Operation.Info), "device-secret")
			var info operations.FirmwareControlTaskInfo
			require.NoError(t, info.Unmarshal(manager.request.Operation.Info))
			got, err := firmwareauth.DecryptDeviceCredentials(cipher, info.DeviceCredentials)
			require.NoError(t, err)
			require.Equal(t, "device-secret", got.GetBmc().GetPassword())
			if !tc.reusePower {
				require.Nil(t, info.PostFirmwarePowerCredentials)
				return
			}
			got, err = firmwareauth.DecryptPowerDeviceCredentials(cipher, info.PostFirmwarePowerCredentials)
			require.NoError(t, err)
			require.Equal(t, "device-secret", got.GetBmc().GetPassword())
			_, err = firmwareauth.DecryptPowerDeviceCredentials(cipher, info.DeviceCredentials)
			require.Error(t, err)

		})
	}
}

func TestFlowServerImpl_PowerControlWithCredentials(t *testing.T) {
	cipher := newServiceTestCipher(t)
	credentials := &pb.DeviceCredentialOverrides{Bmc: &pb.DeviceLogin{Username: "operator", Password: "device-secret"}}
	for _, tc := range []struct {
		name     string
		direct   bool
		key      *secret.Cipher
		wantCode codes.Code
	}{
		{"encrypts before submitting", true, cipher, codes.OK},
		{"direct dispatch required", false, cipher, codes.InvalidArgument},
		{"missing key rejects before submission", true, nil, codes.FailedPrecondition},
	} {
		t.Run(tc.name, func(t *testing.T) {
			manager := &firmwareTaskManager{}
			server := &FlowServerImpl{taskManager: manager, dataCipher: tc.key}
			_, err := server.PowerControlWithCredentials(context.Background(), &pb.PowerControlWithCredentialsRequest{
				Operation: pb.PowerControlOperation_POWER_CONTROL_OPERATION_POWER_ON,
				TargetSpec: &pb.OperationTargetSpec{
					Targets: &pb.OperationTargetSpec_Components{Components: &pb.ComponentTargets{
						Targets: []*pb.ComponentTarget{{Identifier: &pb.ComponentTarget_Id{Id: &pb.UUID{Id: uuid.NewString()}}}},
					}},
				},
				OverrideReadinessCheck:    tc.direct,
				DeviceCredentialOverrides: credentials,
			})
			require.Equal(t, tc.wantCode, status.Code(err))
			if tc.wantCode != codes.OK {
				require.Nil(t, manager.request)
				return
			}
			require.NotContains(t, string(manager.request.Operation.Info), "device-secret")
			var info operations.PowerControlTaskInfo
			require.NoError(t, info.Unmarshal(manager.request.Operation.Info))
			opened, err := firmwareauth.DecryptPowerDeviceCredentials(cipher, info.DeviceCredentials)
			require.NoError(t, err)
			require.Equal(t, "device-secret", opened.GetBmc().GetPassword())
			_, err = firmwareauth.DecryptDeviceCredentials(cipher, info.DeviceCredentials)
			require.Error(t, err, "power ciphertext cannot be used for firmware")
		})
	}
}
