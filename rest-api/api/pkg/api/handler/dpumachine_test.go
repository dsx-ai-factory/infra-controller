// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	"github.com/rs/zerolog"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	tmocks "go.temporal.io/sdk/mocks"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

func TestGetAllDpuMachinesHandler_Handle(t *testing.T) {
	tests := []struct {
		name  string
		roles []string
		// target is the request URL; empty sends the fixture Site with the second page of two, newest first.
		target string
		// expectCore queues the Core DPU ID list and Machines for a request that reaches Core.
		expectCore  bool
		wantStatus  int
		wantMessage string
		// wantDataField is a key expected in the error response data.
		wantDataField string
	}{
		{
			name:       "returns a page of DPU Machines ordered by ID",
			expectCore: true,
			wantStatus: http.StatusOK,
		},
		{
			name:          "rejects a request without a Site ID under its query name",
			target:        "/",
			wantStatus:    http.StatusBadRequest,
			wantMessage:   "Error validating DPU Machine retrieval request data",
			wantDataField: "siteId",
		},
		{
			name:       "rejects unknown query parameters",
			target:     "/?siteId=00000000-0000-0000-0000-000000000001&unknown=true",
			wantStatus: http.StatusBadRequest,
		},
		{
			name:       "rejects the Tenant Admin role",
			roles:      []string{authz.TenantAdminRole},
			wantStatus: http.StatusForbidden,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			fixture := newDpuMachineHandlerFixture(t)
			if tt.roles != nil {
				fixture.setUserRoles(tt.roles...)
			}
			if tt.expectCore {
				fixture.expectProxyResponse(t, &corev1.MachineIdList{MachineIds: []*corev1.MachineId{
					{Id: "dpu-2"},
					{Id: "dpu-1"},
					{Id: "dpu-3"},
				}})
				fixture.expectProxyResponse(t, &corev1.MachineList{Machines: []*corev1.Machine{
					{
						Id:    &corev1.MachineId{Id: "dpu-2"},
						State: "Ready",
						Status: &corev1.MachineStatus{
							AssociatedHostMachineId: &corev1.MachineId{Id: "host-2"},
						},
					},
					{
						Id:    &corev1.MachineId{Id: "dpu-3"},
						State: "Ready",
						Status: &corev1.MachineStatus{
							AssociatedHostMachineId: &corev1.MachineId{Id: "host-3"},
							LldpNeighbors: []*corev1.InterfaceLldp{
								{
									MacAddress: "02:00:00:00:02:a0",
									Lldp:       &corev1.LldpSwitchData{Name: "leaf-switch-01", LocalPort: "p0"},
								},
							},
						},
					},
				}})
			}
			target := tt.target
			if target == "" {
				target = "/?siteId=" + fixture.SiteID + "&pageNumber=1&pageSize=2&orderBy=ID_DESC"
			}

			handler := NewGetAllDpuMachinesHandler(fixture.DBSession, fixture.SiteClientPool)
			rec := fixture.request(t, handler.Handle, http.MethodGet, target, "", "")
			require.Equal(t, tt.wantStatus, rec.Code, rec.Body.String())
			if tt.wantStatus != http.StatusOK {
				assert.Empty(t, fixture.proxiedReqs)
				if tt.wantMessage != "" {
					var apiErr struct {
						Message string         `json:"message"`
						Data    map[string]any `json:"data"`
					}
					require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &apiErr))
					assert.Equal(t, tt.wantMessage, apiErr.Message)
					if tt.wantDataField != "" {
						assert.Contains(t, apiErr.Data, tt.wantDataField)
					}
				}
				return
			}

			require.Len(t, fixture.proxiedReqs, 2)
			fixture.assertSharedDeadline(t)

			var search corev1.MachineSearchConfig
			require.NoError(t, protojson.Unmarshal(fixture.proxiedReqs[0].RequestJSON, &search))
			assert.True(t, search.GetIncludeDpus())
			assert.True(t, search.GetExcludeHosts())
			assert.Equal(t, corev1.Forge_FindMachineIds_FullMethodName, fixture.proxiedReqs[0].FullMethod)

			var byIDs corev1.MachinesByIdsRequest
			require.NoError(t, protojson.Unmarshal(fixture.proxiedReqs[1].RequestJSON, &byIDs))
			require.Len(t, byIDs.GetMachineIds(), 2)
			assert.Equal(t, []string{"dpu-3", "dpu-2"}, []string{
				byIDs.GetMachineIds()[0].GetId(),
				byIDs.GetMachineIds()[1].GetId(),
			})
			assert.Equal(t, corev1.Forge_FindMachinesByIds_FullMethodName, fixture.proxiedReqs[1].FullMethod)

			var response []model.APIDpuMachine
			require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
			require.Len(t, response, 2)
			assert.Equal(t, "dpu-3", response[0].ID)
			assert.Equal(t, "host-3", response[0].HostMachineID)
			assert.Nil(t, response[0].DpuNetworkConfig)
			assert.Equal(t, "dpu-2", response[1].ID)
			assert.Equal(t, "host-2", response[1].HostMachineID)
			assert.Equal(t, fixture.SiteID, response[0].SiteID)
			assert.Equal(t, fixture.providerID, response[0].InfrastructureProviderID)

			// LLDP neighbors from MachineStatus reach the wire under lldpNeighbors,
			// rendered as [] rather than omitted when nothing was reported.
			var rawResponse []map[string]json.RawMessage
			require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &rawResponse))
			require.Len(t, response[0].LldpNeighbors, 1)
			assert.Equal(t, "leaf-switch-01", response[0].LldpNeighbors[0].Name)
			assert.Equal(t, "02:00:00:00:02:a0", response[0].LldpNeighbors[0].MacAddress)
			assert.JSONEq(t, `[]`, string(rawResponse[1]["lldpNeighbors"]))

			var pageResponse pagination.PageResponse
			require.NoError(t, json.Unmarshal([]byte(rec.Header().Get(pagination.ResponseHeaderName)), &pageResponse))
			assert.Equal(t, 3, pageResponse.Total)
			assert.Equal(t, dpuMachineOrderByIDDesc, *pageResponse.OrderBy)
		})
	}
}

func TestGetDpuMachineHandler_Handle(t *testing.T) {
	tests := []struct {
		name               string
		roles              []string
		target             func(*dpuMachineHandlerFixture) string
		expectSearch       bool
		searchMachineIDs   []string
		machine            *corev1.Machine
		networkConfig      *corev1.ManagedHostNetworkConfigResponse
		wantStatus         int
		wantNetworkConfig  bool
		wantProxiedMethods []string
		wantErrorMessage   string
		// wantDataField is a key expected in the error response data.
		wantDataField string
	}{
		{
			name: "retrieves DPU without network configuration by default",
			target: func(f *dpuMachineHandlerFixture) string {
				return "/?siteId=" + f.SiteID
			},
			machine: &corev1.Machine{
				Id:          &corev1.MachineId{Id: "dpu-1"},
				MachineType: corev1.MachineType_DPU,
				State:       "Ready",
				Status: &corev1.MachineStatus{
					AssociatedHostMachineId: &corev1.MachineId{Id: "host-1"},
				},
			},
			expectSearch:       true,
			searchMachineIDs:   []string{"dpu-1"},
			wantStatus:         http.StatusOK,
			wantProxiedMethods: []string{corev1.Forge_FindMachineIds_FullMethodName, corev1.Forge_FindMachinesByIds_FullMethodName},
		},
		{
			name: "includes network configuration when requested",
			target: func(f *dpuMachineHandlerFixture) string {
				return "/?siteId=" + f.SiteID + "&includeNetworkConfig=true"
			},
			machine: &corev1.Machine{
				Id:          &corev1.MachineId{Id: "dpu-1"},
				MachineType: corev1.MachineType_DPU,
				State:       "Ready",
				Status: &corev1.MachineStatus{
					AssociatedHostMachineId: &corev1.MachineId{Id: "host-1"},
				},
			},
			expectSearch:      true,
			searchMachineIDs:  []string{"dpu-1"},
			networkConfig:     &corev1.ManagedHostNetworkConfigResponse{Asn: 65001},
			wantStatus:        http.StatusOK,
			wantNetworkConfig: true,
			wantProxiedMethods: []string{
				corev1.Forge_FindMachineIds_FullMethodName,
				corev1.Forge_FindMachinesByIds_FullMethodName,
				corev1.Forge_GetManagedHostNetworkConfig_FullMethodName,
			},
		},
		{
			name: "rejects a host Machine ID",
			target: func(f *dpuMachineHandlerFixture) string {
				return "/?siteId=" + f.SiteID
			},
			machine: &corev1.Machine{
				Id:          &corev1.MachineId{Id: "dpu-1"},
				MachineType: corev1.MachineType_HOST,
			},
			expectSearch:       true,
			searchMachineIDs:   []string{"dpu-1"},
			wantStatus:         http.StatusNotFound,
			wantProxiedMethods: []string{corev1.Forge_FindMachineIds_FullMethodName, corev1.Forge_FindMachinesByIds_FullMethodName},
			wantErrorMessage:   "Could not find DPU Machine with specified ID",
		},
		{
			name: "returns not found without forwarding an absent ID",
			target: func(f *dpuMachineHandlerFixture) string {
				return "/?siteId=" + f.SiteID
			},
			expectSearch:       true,
			searchMachineIDs:   []string{"dpu-2"},
			wantStatus:         http.StatusNotFound,
			wantProxiedMethods: []string{corev1.Forge_FindMachineIds_FullMethodName},
			wantErrorMessage:   "Could not find DPU Machine with specified ID",
		},
		{
			name:             "rejects a request without a Site ID under its query name",
			target:           func(*dpuMachineHandlerFixture) string { return "/" },
			wantStatus:       http.StatusBadRequest,
			wantErrorMessage: "Error validating DPU Machine retrieval request data",
			wantDataField:    "siteId",
		},
		{
			name: "rejects unknown query parameters",
			target: func(f *dpuMachineHandlerFixture) string {
				return "/?siteId=" + f.SiteID + "&unknown=true"
			},
			wantStatus: http.StatusBadRequest,
		},
		{
			name: "rejects malformed network configuration flag",
			target: func(f *dpuMachineHandlerFixture) string {
				return "/?siteId=" + f.SiteID + "&includeNetworkConfig=invalid"
			},
			wantStatus: http.StatusBadRequest,
		},
		{
			name:  "rejects tenant role",
			roles: []string{authz.TenantAdminRole},
			target: func(f *dpuMachineHandlerFixture) string {
				return "/?siteId=" + f.SiteID
			},
			wantStatus: http.StatusForbidden,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			fixture := newDpuMachineHandlerFixture(t)
			if tt.roles != nil {
				fixture.setUserRoles(tt.roles...)
			}
			if tt.expectSearch {
				machineIDs := make([]*corev1.MachineId, 0, len(tt.searchMachineIDs))
				for _, machineID := range tt.searchMachineIDs {
					machineIDs = append(machineIDs, &corev1.MachineId{Id: machineID})
				}
				fixture.expectProxyResponse(t, &corev1.MachineIdList{MachineIds: machineIDs})
			}
			if tt.machine != nil {
				fixture.expectProxyResponse(t, &corev1.MachineList{Machines: []*corev1.Machine{tt.machine}})
			}
			if tt.networkConfig != nil {
				fixture.expectProxyResponse(t, tt.networkConfig)
			}

			handler := NewGetDpuMachineHandler(fixture.DBSession, fixture.SiteClientPool)
			rec := fixture.request(t, handler.Handle, http.MethodGet, tt.target(fixture), "", "dpu-1")
			assert.Equal(t, tt.wantStatus, rec.Code)
			require.Len(t, fixture.proxiedReqs, len(tt.wantProxiedMethods))
			if len(tt.wantProxiedMethods) > 1 {
				fixture.assertSharedDeadline(t)
			}
			for i, wantMethod := range tt.wantProxiedMethods {
				assert.Equal(t, wantMethod, fixture.proxiedReqs[i].FullMethod)
			}
			if tt.expectSearch {
				var searchRequest corev1.MachineSearchConfig
				require.NoError(t, protojson.Unmarshal(fixture.proxiedReqs[0].RequestJSON, &searchRequest))
				assert.True(t, searchRequest.GetIncludeDpus())
				assert.True(t, searchRequest.GetExcludeHosts())
			}
			if tt.wantNetworkConfig {
				var networkConfigRequest corev1.ManagedHostNetworkConfigRequest
				require.NoError(t, protojson.Unmarshal(fixture.proxiedReqs[2].RequestJSON, &networkConfigRequest))
				assert.Equal(t, "dpu-1", networkConfigRequest.GetDpuMachineId().GetId())
			}

			if tt.wantStatus == http.StatusOK {
				var response model.APIDpuMachine
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
				assert.Equal(t, "dpu-1", response.ID)
				assert.Equal(t, "host-1", response.HostMachineID)
				assert.Equal(t, tt.wantNetworkConfig, response.DpuNetworkConfig != nil)
			}
			if tt.wantErrorMessage != "" {
				var apiErr struct {
					Message string         `json:"message"`
					Data    map[string]any `json:"data"`
				}
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &apiErr))
				assert.Equal(t, tt.wantErrorMessage, apiErr.Message)
				if tt.wantDataField != "" {
					assert.Contains(t, apiErr.Data, tt.wantDataField)
				}
			}
		})
	}
}

func TestResolveDpuMachine(t *testing.T) {
	dpuMachine := &corev1.Machine{
		Id:          &corev1.MachineId{Id: "dpu-1"},
		MachineType: corev1.MachineType_DPU,
		Status:      &corev1.MachineStatus{AssociatedHostMachineId: &corev1.MachineId{Id: "host-1"}},
	}
	coreFailure := testMachineCoreFailure(status.Error(codes.Internal, "Core failed the Machine lookup"))

	tests := []struct {
		name  string
		setup func(*testing.T, *dpuMachineHandlerFixture)
		// dpuMachineID overrides the requested DPU Machine ID; nil requests "dpu-1".
		dpuMachineID *string
		siteID       func(*dpuMachineHandlerFixture) string
		wantCode     int
		wantMessage  string
		// wantCoreMessage is the Core status message expected within the proxy's rendering of it.
		wantCoreMessage    string
		wantProxiedMethods []string
	}{
		{
			name: "returns the DPU Machine with its Site and Site client",
			setup: func(t *testing.T, f *dpuMachineHandlerFixture) {
				f.expectDpuMachine(t, dpuMachine)
			},
			wantProxiedMethods: []string{corev1.Forge_FindMachineIds_FullMethodName, corev1.Forge_FindMachinesByIds_FullMethodName},
		},
		{
			name:         "rejects an empty DPU Machine ID before any lookup",
			dpuMachineID: cutil.GetPtr(""),
			siteID:       func(*dpuMachineHandlerFixture) string { return uuid.NewString() },
			wantCode:     http.StatusBadRequest,
			wantMessage:  "DPU Machine ID was not specified in URL",
		},
		{
			name: "returns not found without looking up an ID Core does not list as a DPU",
			setup: func(t *testing.T, f *dpuMachineHandlerFixture) {
				f.expectProxyResponse(t, &corev1.MachineIdList{MachineIds: []*corev1.MachineId{{Id: "dpu-2"}}})
			},
			wantCode:           http.StatusNotFound,
			wantMessage:        "Could not find DPU Machine with specified ID",
			wantProxiedMethods: []string{corev1.Forge_FindMachineIds_FullMethodName},
		},
		{
			name: "returns not found for a host Machine",
			setup: func(t *testing.T, f *dpuMachineHandlerFixture) {
				f.expectDpuMachine(t, &corev1.Machine{Id: &corev1.MachineId{Id: "dpu-1"}, MachineType: corev1.MachineType_HOST})
			},
			wantCode:           http.StatusNotFound,
			wantMessage:        "Could not find DPU Machine with specified ID",
			wantProxiedMethods: []string{corev1.Forge_FindMachineIds_FullMethodName, corev1.Forge_FindMachinesByIds_FullMethodName},
		},
		{
			name: "surfaces a Core failure listing DPU Machine IDs",
			setup: func(_ *testing.T, f *dpuMachineHandlerFixture) {
				f.expectProxyError(coreFailure)
			},
			wantCode:           http.StatusInternalServerError,
			wantCoreMessage:    "Core failed the Machine lookup",
			wantProxiedMethods: []string{corev1.Forge_FindMachineIds_FullMethodName},
		},
		{
			name: "surfaces a Core failure retrieving the DPU Machine",
			setup: func(t *testing.T, f *dpuMachineHandlerFixture) {
				f.expectProxyResponse(t, &corev1.MachineIdList{MachineIds: []*corev1.MachineId{{Id: "dpu-1"}}})
				f.expectProxyError(coreFailure)
			},
			wantCode:           http.StatusInternalServerError,
			wantCoreMessage:    "Core failed the Machine lookup",
			wantProxiedMethods: []string{corev1.Forge_FindMachineIds_FullMethodName, corev1.Forge_FindMachinesByIds_FullMethodName},
		},
		{
			name: "rejects the Tenant Admin role",
			setup: func(_ *testing.T, f *dpuMachineHandlerFixture) {
				f.setUserRoles(authz.TenantAdminRole)
			},
			wantCode:    http.StatusForbidden,
			wantMessage: "User does not have Provider Admin role with org",
		},
		{
			name: "rejects the Provider Viewer role",
			setup: func(_ *testing.T, f *dpuMachineHandlerFixture) {
				f.setUserRoles(authz.ProviderViewerRole)
			},
			wantCode:    http.StatusForbidden,
			wantMessage: "User does not have Provider Admin role with org",
		},
		{
			name:     "rejects a Site that does not exist",
			siteID:   func(*dpuMachineHandlerFixture) string { return uuid.NewString() },
			wantCode: http.StatusBadRequest,
		},
		{
			name: "rejects a Site that is not Registered",
			setup: func(t *testing.T, f *dpuMachineHandlerFixture) {
				_, err := cdbm.NewSiteDAO(f.DBSession).Update(context.Background(), nil, cdbm.SiteUpdateInput{
					SiteID: uuid.MustParse(f.SiteID),
					Status: cutil.GetPtr(cdbm.SiteStatusError),
				})
				require.NoError(t, err)
			},
			wantCode:    http.StatusBadRequest,
			wantMessage: "Site is not in Registered state, unable to execute operation on Site",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			fixture := newDpuMachineHandlerFixture(t)
			if tt.setup != nil {
				tt.setup(t, fixture)
			}
			siteID := fixture.SiteID
			if tt.siteID != nil {
				siteID = tt.siteID(fixture)
			}
			dpuMachineID := "dpu-1"
			if tt.dpuMachineID != nil {
				dpuMachineID = *tt.dpuMachineID
			}

			user, ok := fixture.User.(*cdbm.User)
			require.True(t, ok)
			stc, site, machine, apiErr := resolveDpuMachine(common.AuthorizeProviderSiteForCoreInput{
				Ctx:       context.Background(),
				Logger:    zerolog.Nop(),
				DBSession: fixture.DBSession,
				SCP:       fixture.SiteClientPool,
				Org:       fixture.Org,
				User:      user,
				SiteID:    siteID,
			}, dpuMachineID)

			require.Equal(t, tt.wantProxiedMethods, fixture.proxiedMethods())
			if tt.wantCode != 0 {
				require.NotNil(t, apiErr)
				assert.Nil(t, stc)
				assert.Nil(t, site)
				assert.Nil(t, machine)
				assert.Equal(t, tt.wantCode, apiErr.Code)
				if tt.wantMessage != "" {
					assert.Equal(t, tt.wantMessage, apiErr.Message)
				}
				if tt.wantCoreMessage != "" {
					assert.Contains(t, apiErr.Message, tt.wantCoreMessage)
					assert.Nil(t, apiErr.Data)
				}
				return
			}

			require.Nil(t, apiErr)
			require.NotNil(t, machine)
			require.NotNil(t, site)
			assert.Equal(t, "dpu-1", machine.GetId().GetId())
			assert.Equal(t, "host-1", machine.GetStatus().GetAssociatedHostMachineId().GetId())
			assert.Equal(t, fixture.SiteID, site.ID.String())
			assert.Same(t, fixture.tsc, stc)

			var search corev1.MachineSearchConfig
			require.NoError(t, protojson.Unmarshal(fixture.proxiedReqs[0].RequestJSON, &search))
			assert.True(t, search.GetIncludeDpus())
			assert.True(t, search.GetExcludeHosts())
			var byIDs corev1.MachinesByIdsRequest
			require.NoError(t, protojson.Unmarshal(fixture.proxiedReqs[1].RequestJSON, &byIDs))
			require.Len(t, byIDs.GetMachineIds(), 1)
			assert.Equal(t, "dpu-1", byIDs.GetMachineIds()[0].GetId())
		})
	}
}

// dpuMachineHandlerFixture is a Registered Site owned by a Provider Admin, a
// host Machine in the REST DB, and a Site client that replays queued Core proxy
// results in order while recording each proxied request and its deadline.
type dpuMachineHandlerFixture struct {
	common.TestSetupProviderMachineHandlerFixture
	providerID  string
	tsc         *tmocks.Client
	proxiedReqs []grpcproxy.Request
	deadlines   []time.Time
}

func newDpuMachineHandlerFixture(t *testing.T) *dpuMachineHandlerFixture {
	t.Helper()
	base := common.NewTestSetupProviderMachineHandlerFixture(t, nil)
	site, err := cdbm.NewSiteDAO(base.DBSession).GetByID(context.Background(), nil, uuid.MustParse(base.SiteID), nil, false, false)
	require.NoError(t, err)

	tsc := &tmocks.Client{}
	base.SiteClientPool.IDClientMap[base.SiteID] = tsc
	return &dpuMachineHandlerFixture{
		TestSetupProviderMachineHandlerFixture: base,
		providerID:                             site.InfrastructureProviderID.String(),
		tsc:                                    tsc,
	}
}

// setUserRoles replaces the caller with an org member holding only the given roles.
func (f *dpuMachineHandlerFixture) setUserRoles(roles ...string) {
	f.User = &cdbm.User{OrgData: cdbm.OrgData{f.Org: cdbm.Org{Name: f.Org, Roles: roles}}}
}

func (f *dpuMachineHandlerFixture) expectProxyResult(run func(mock.Arguments), err error) {
	wrun := &tmocks.WorkflowRun{}
	get := wrun.On("Get", mock.Anything, mock.Anything)
	if run != nil {
		get = get.Run(run)
	}
	get.Return(err).Once()
	f.tsc.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName, mock.Anything).
		Run(func(args mock.Arguments) {
			f.proxiedReqs = append(f.proxiedReqs, args.Get(3).(grpcproxy.Request))
			deadline, _ := args.Get(0).(context.Context).Deadline()
			f.deadlines = append(f.deadlines, deadline)
		}).Return(wrun, nil).Once()
}

// expectProxyResponse queues a successful Core response for the next proxied call.
func (f *dpuMachineHandlerFixture) expectProxyResponse(t *testing.T, response proto.Message) {
	t.Helper()
	f.expectProxyResult(func(args mock.Arguments) {
		out := args.Get(1).(*grpcproxy.Response)
		responseJSON, err := protojson.Marshal(response)
		require.NoError(t, err)
		out.ResponseJSON = responseJSON
	}, nil)
}

// expectProxyError queues a Core failure for the next proxied call.
func (f *dpuMachineHandlerFixture) expectProxyError(err error) {
	f.expectProxyResult(nil, err)
}

// expectDpuMachine queues the two Core responses resolveDpuMachine reads for machine.
func (f *dpuMachineHandlerFixture) expectDpuMachine(t *testing.T, machine *corev1.Machine) {
	t.Helper()
	f.expectProxyResponse(t, &corev1.MachineIdList{MachineIds: []*corev1.MachineId{machine.GetId()}})
	f.expectProxyResponse(t, &corev1.MachineList{Machines: []*corev1.Machine{machine}})
}

func (f *dpuMachineHandlerFixture) proxiedMethods() []string {
	var methods []string
	for _, req := range f.proxiedReqs {
		methods = append(methods, req.FullMethod)
	}
	return methods
}

// assertSharedDeadline checks that every proxied call of one request ran under
// the same deadline. Each Core call caps its own wait, so calls made without
// a shared request deadline would each end later than the one before.
func (f *dpuMachineHandlerFixture) assertSharedDeadline(t *testing.T) {
	t.Helper()
	require.NotEmpty(t, f.deadlines)
	for _, deadline := range f.deadlines[1:] {
		assert.Equal(t, f.deadlines[0], deadline)
	}
}

// request sends one request for dpuMachineID through handler. An empty body sends no JSON payload.
func (f *dpuMachineHandlerFixture) request(t *testing.T, handler echo.HandlerFunc, method, target, body, dpuMachineID string) *httptest.ResponseRecorder {
	t.Helper()
	e := echo.New()
	req := httptest.NewRequest(method, target, strings.NewReader(body))
	if body != "" {
		req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
	}
	rec := httptest.NewRecorder()
	ec := e.NewContext(req, rec)
	ec.SetParamNames("orgName", "id")
	ec.SetParamValues(f.Org, dpuMachineID)
	ec.Set("user", f.User)
	require.NoError(t, handler(ec))
	return rec
}
