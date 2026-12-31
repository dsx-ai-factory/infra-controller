// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package api

import (
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/labstack/echo/v4"

	"github.com/NVIDIA/infra-controller/rest-api/api/internal/config"
	apiHandler "github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	"github.com/stretchr/testify/assert"

	temporalClient "go.temporal.io/sdk/client"
	tmocks "go.temporal.io/sdk/mocks"
)

func TestNewAPIRoutes(t *testing.T) {
	type args struct {
		dbSession *cdb.Session
		tc        temporalClient.Client
		tnc       temporalClient.NamespaceClient
		scp       *sc.ClientPool
		cfg       *config.Config
	}

	tc := &tmocks.Client{}
	tnc := &tmocks.NamespaceClient{}

	cfg := common.GetTestConfig()
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)

	routeCount := map[string]int{
		"metadata":                  1,
		"credential":                4,
		"measured-boot":             6,
		"attestation":               10,
		"site-explorer":             2,
		"service-account":           1,
		"infrastructure-provider":   4,
		"tenant":                    8,
		"tenant-account":            5,
		"site":                      8,
		"vpc":                       10,
		"vpcpeering":                4,
		"vpcprefix":                 5,
		"ip-block":                  6,
		"instance":                  8,
		"interface":                 1,
		"infiniband-interface":      2,
		"infiniband-partition":      5,
		"spectrumx-partition":       4,
		"dhcp-option-set":           5,
		"nvlink-interface":          2,
		"nvlink-logical-partition":  4,
		"expected-machine":          11,
		"expected-power-shelf":      7,
		"expected-rack":             8,
		"expected-rack-group":       8,
		"expected-switch":           7,
		"instance-type":             5,
		"machine":                   27,
		"allocation":                6,
		"subnet":                    5,
		"machine-instance-type":     3,
		"user":                      1,
		"operating-system":          5,
		"ipxe-template":             2,
		"sshkey":                    5,
		"sshkeygroup":               5,
		"machine-capability":        1,
		"audit":                     2,
		"network-security-group":    5,
		"machine-validation":        11,
		"dpu-extension-service":     7,
		"sku":                       5,
		"task":                      3,
		"rule":                      5,
		"automation":                11,
		"run":                       8,
		"domain":                    13,
		"rack":                      20,
		"tray":                      16,
		"stats":                     4,
		"identity-config":           3,
		"identity-token-delegation": 3,
		"identity-reencrypt":        1,
		"firmware-config":           2,
	}

	totalRouteCount := 0
	for _, v := range routeCount {
		totalRouteCount += v
	}

	tests := []struct {
		name string
		args args
	}{
		{
			name: "test initializing API routes",
			args: args{
				dbSession: &cdb.Session{},
				tc:        tc,
				tnc:       tnc,
				scp:       scp,
				cfg:       cfg,
			},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := NewAPIRoutes(tt.args.dbSession, tt.args.tc, tt.args.tnc, tt.args.scp, tt.args.cfg, nil)

			assert.Equal(t, totalRouteCount, len(got))
			for _, resource := range []string{"machine", "tray"} {
				assertRouteExists(t, got, http.MethodPost, "/org/:orgName/"+cfg.GetAPIName()+"/"+resource+"/:id/decommission")
			}

			for _, resource := range []string{"switch", "power-shelf"} {
				for _, route := range got {
					assert.NotEqual(t, "/org/:orgName/"+cfg.GetAPIName()+"/"+resource+"/:id/decommission", route.Path)
				}
			}

			for _, route := range got {
				assert.Contains(t, route.Path, "/org/:orgName/"+cfg.GetAPIName())
			}

			expectedInventoryBatchPaths := []string{
				"/expected-machine",
				"/expected-power-shelf",
				"/expected-switch",
			}
			for _, path := range expectedInventoryBatchPaths {
				allPath := "/org/:orgName/" + cfg.GetAPIName() + path + "/all"
				itemPath := "/org/:orgName/" + cfg.GetAPIName() + path + "/:id"
				assertRouteExists(t, got, http.MethodPut, allPath)
				assertRouteExists(t, got, http.MethodDelete, allPath)
				assertRouteBefore(t, got, http.MethodDelete, allPath, http.MethodDelete, itemPath)
			}

			rackPath := "/org/:orgName/" + cfg.GetAPIName() + "/expected-rack"
			assertRouteExists(t, got, http.MethodPut, rackPath)
			assertRouteExists(t, got, http.MethodPut, rackPath+"/all")
			assertRouteExists(t, got, http.MethodDelete, rackPath+"/all")
			assertRouteBefore(t, got, http.MethodDelete, rackPath+"/all", http.MethodDelete, rackPath+"/:id")

			rackGroupPath := "/org/:orgName/" + cfg.GetAPIName() + "/expected-rack-group"
			for _, method := range []string{http.MethodPost, http.MethodGet, http.MethodPut} {
				assertRouteExists(t, got, method, rackGroupPath)
			}
			for _, method := range []string{http.MethodGet, http.MethodPatch, http.MethodDelete} {
				assertRouteExists(t, got, method, rackGroupPath+"/:id")
			}
			assertRouteExists(t, got, http.MethodPut, rackGroupPath+"/all")
			assertRouteExists(t, got, http.MethodDelete, rackGroupPath+"/all")
			assertRouteBefore(t, got, http.MethodDelete, rackGroupPath+"/all", http.MethodDelete, rackGroupPath+"/:id")

			bmcCredentialPath := "/org/:orgName/" + cfg.GetAPIName() + "/credential/bmc"
			assertRouteExists(t, got, http.MethodPut, bmcCredentialPath)
			reencryptPath := "/org/:orgName/" + cfg.GetAPIName() + "/site/:siteID/tenant-identity/re-encrypt"
			assertRouteExists(t, got, http.MethodPost, reencryptPath)
			siteExplorerEndpointPath := "/org/:orgName/" + cfg.GetAPIName() + "/site-explorer/endpoint"
			assertRouteExists(t, got, http.MethodGet, siteExplorerEndpointPath)
			siteExplorerActionPath := "/org/:orgName/" + cfg.GetAPIName() + "/site-explorer/endpoint/action"
			assertRouteExists(t, got, http.MethodPost, siteExplorerActionPath)
			rackHealthReportPath := "/org/:orgName/" + cfg.GetAPIName() + "/rack/:id/health-report"
			assertRouteExists(t, got, http.MethodGet, rackHealthReportPath)
			assertRouteExists(t, got, http.MethodPut, rackHealthReportPath)
			assertRouteExists(t, got, http.MethodDelete, rackHealthReportPath+"/:source")
			rackPowerPath := "/org/:orgName/" + cfg.GetAPIName() + "/rack/:id/power"
			assertRouteExists(t, got, http.MethodGet, rackPowerPath)
			assertRouteExists(t, got, http.MethodPatch, rackPowerPath)
			rackTaskPowerPath := "/org/:orgName/" + cfg.GetAPIName() + "/rack/task/power"
			assertRouteExists(t, got, http.MethodGet, rackTaskPowerPath)
			assertRouteBefore(t, got, http.MethodGet, rackTaskPowerPath, http.MethodGet, "/org/:orgName/"+cfg.GetAPIName()+"/rack/task/:id")
			assertRouteBefore(t, got, http.MethodGet, rackTaskPowerPath, http.MethodGet, rackPowerPath)

			rackFirmwarePath := "/org/:orgName/" + cfg.GetAPIName() + "/rack/:id/firmware"
			assertRouteExists(t, got, http.MethodGet, rackFirmwarePath)
			assertRouteExists(t, got, http.MethodPatch, rackFirmwarePath)
			rackTaskFirmwarePath := "/org/:orgName/" + cfg.GetAPIName() + "/rack/task/firmware"
			assertRouteExists(t, got, http.MethodGet, rackTaskFirmwarePath)
			assertRouteBefore(t, got, http.MethodGet, rackTaskFirmwarePath, http.MethodGet, "/org/:orgName/"+cfg.GetAPIName()+"/rack/task/:id")
			assertRouteBefore(t, got, http.MethodGet, rackTaskFirmwarePath, http.MethodGet, rackFirmwarePath)

			// Exercise Echo's selection among the actual routes. An inventory ID
			// may equal the static task prefix; ordinary task UUIDs must still work.
			router := echo.New()
			router.Use(func(next echo.HandlerFunc) echo.HandlerFunc {
				return func(c echo.Context) error {
					// An authenticated non-member must reach the handler and stop before DB use.
					c.Set("user", &cdbm.User{})
					return next(c)
				}
			})
			for _, route := range got {
				router.Add(route.Method, route.Path, route.Handler.Handle)
			}
			for _, selection := range []struct {
				name   string
				method string
				path   string
				want   RequestHandler
			}{
				{"current tenant routing profile", http.MethodGet, "/tenant/current/routing-profile", apiHandler.NewGetTenantRoutingProfileHandler(tt.args.dbSession, scp)},
				{"tenant routing profile by ID", http.MethodGet, "/tenant/00000000-0000-4000-8000-000000000001/routing-profile", apiHandler.NewGetTenantRoutingProfileHandler(tt.args.dbSession, scp)},
				// GET and PATCH must select their respective firmware handlers.
				{"tray firmware", http.MethodGet, "/tray/tray-01/firmware", apiHandler.NewGetTrayFirmwareStateHandler(tt.args.dbSession, scp)},
				{"tray firmware update", http.MethodPatch, "/tray/tray-01/firmware", apiHandler.NewUpdateTrayFirmwareHandler(tt.args.dbSession, tc, scp, cfg)},
				// A static-looking inventory ID remains a tray selector on the new route.
				{"tray named firmware", http.MethodGet, "/tray/firmware/firmware", apiHandler.NewGetTrayFirmwareStateHandler(tt.args.dbSession, scp)},
				// A normal external ID follows the new parameterized power route.
				{"rack power", http.MethodGet, "/rack/rack-01/power", apiHandler.NewGetRackPowerStateHandler(tt.args.dbSession, scp)},
				// The existing task route must not capture a valid rack inventory ID.
				{"rack named task", http.MethodGet, "/rack/task/power", apiHandler.NewGetRackPowerStateHandler(tt.args.dbSession, scp).ForRack("task")},
				// PATCH retains its existing parameterized handler for the same rack ID.
				{"power control rack named task", http.MethodPatch, "/rack/task/power", apiHandler.NewUpdateRackPowerStateHandler(tt.args.dbSession, tc, scp, cfg)},
				// Rack firmware GET has its own handler and preserves the existing update.
				{"rack firmware", http.MethodGet, "/rack/rack-01/firmware", apiHandler.NewGetRackFirmwareStateHandler(tt.args.dbSession, scp)},
				{"rack firmware named task", http.MethodGet, "/rack/task/firmware", apiHandler.NewGetRackFirmwareStateHandler(tt.args.dbSession, scp).ForRack("task")},
				{"firmware update rack named task", http.MethodPatch, "/rack/task/firmware", apiHandler.NewUpdateRackFirmwareHandler(tt.args.dbSession, tc, scp, cfg)},
				// A valid task lookup continues to reach the original task handler.
				{"rack task lookup", http.MethodGet, "/rack/task/00000000-0000-4000-8000-000000000001", apiHandler.NewGetTaskHandler(tt.args.dbSession, tc, scp, cfg)},
				{"list automation bindings", http.MethodGet, "/task/automation/rule/binding", apiHandler.NewGetAllAutomationRuleBindingHandler(tt.args.dbSession, scp, cfg)},
				{"create automation binding", http.MethodPost, "/task/automation/rule/binding", apiHandler.NewCreateAutomationRuleBindingHandler(tt.args.dbSession, scp, cfg)},
				{"update automation binding", http.MethodPatch, "/task/automation/rule/binding", apiHandler.NewUpdateAutomationRuleBindingHandler(tt.args.dbSession, scp, cfg)},
				{"delete automation binding", http.MethodDelete, "/task/automation/rule/binding", apiHandler.NewDeleteAutomationRuleBindingHandler(tt.args.dbSession, scp, cfg)},
				{"effective Rack rule", http.MethodGet, "/task/automation/rule/rack/rack-17", apiHandler.NewGetRackAutomationRuleHandler(tt.args.dbSession, scp, cfg)},
			} {
				t.Run(selection.name, func(t *testing.T) {
					request := httptest.NewRequest(selection.method, "/org/test-org/"+cfg.GetAPIName()+selection.path, nil)
					ctx := router.NewContext(request, httptest.NewRecorder())

					router.Router().Find(request.Method, request.URL.Path, ctx)

					var selected RequestHandler
					for _, route := range got {
						if route.Method == request.Method && route.Path == ctx.Path() {
							selected = route.Handler
						}
					}
					assert.Equal(t, selection.want, selected)
					switch selection.want.(type) {
					case apiHandler.GetTrayFirmwareStateHandler, apiHandler.GetRackFirmwareStateHandler:
						response := httptest.NewRecorder()
						router.ServeHTTP(response, request)
						assert.Equal(t, http.StatusForbidden, response.Code)
						assert.Contains(t, response.Body.String(), "Failed to validate membership for org")
					}
				})
			}
			removedBindingRequest := httptest.NewRequest(http.MethodPut, "/org/test-org/"+cfg.GetAPIName()+"/task/automation/rule/binding", nil)
			removedBindingResponse := httptest.NewRecorder()
			router.ServeHTTP(removedBindingResponse, removedBindingRequest)
			assert.Equal(t, http.StatusMethodNotAllowed, removedBindingResponse.Code)

			trayPowerPath := "/org/:orgName/" + cfg.GetAPIName() + "/tray/:id/power"
			assertRouteExists(t, got, http.MethodPost, "/org/:orgName/"+cfg.GetAPIName()+"/tray/:id/factory-reset")
			assertRouteExists(t, got, http.MethodPost, "/org/:orgName/"+cfg.GetAPIName()+"/domain/nvlink/:id/factory-reset")
			assertRouteExists(t, got, http.MethodGet, trayPowerPath)
			assertRouteExists(t, got, http.MethodPatch, trayPowerPath)
			// Verify the read route uses the power-state handler, not the power mutation handler.
			for _, route := range got {
				if route.Method == http.MethodGet && route.Path == trayPowerPath {
					assert.IsType(t, apiHandler.GetTrayPowerStateHandler{}, route.Handler)
				}
			}
			trayFirmwarePath := "/org/:orgName/" + cfg.GetAPIName() + "/tray/:id/firmware"
			assertRouteExists(t, got, http.MethodGet, trayFirmwarePath)
			assertRouteExists(t, got, http.MethodPatch, trayFirmwarePath)
			trayHealthReportPath := "/org/:orgName/" + cfg.GetAPIName() + "/tray/:id/health-report"
			assertRouteExists(t, got, http.MethodGet, trayHealthReportPath)
			assertRouteExists(t, got, http.MethodPut, trayHealthReportPath)
			assertRouteExists(t, got, http.MethodDelete, trayHealthReportPath+"/:source")
			uefiCredentialPath := "/org/:orgName/" + cfg.GetAPIName() + "/credential/uefi"
			assertRouteExists(t, got, http.MethodPost, uefiCredentialPath)
			measuredBootPath := "/org/:orgName/" + cfg.GetAPIName() + "/measured-boot"
			assertRouteExists(t, got, http.MethodPost, measuredBootPath+"/trusted-machine")
			assertRouteExists(t, got, http.MethodGet, measuredBootPath+"/trusted-machine")
			assertRouteExists(t, got, http.MethodDelete, measuredBootPath+"/trusted-machine/:id")
			assertRouteExists(t, got, http.MethodPost, measuredBootPath+"/trusted-profile")
			assertRouteExists(t, got, http.MethodGet, measuredBootPath+"/trusted-profile")
			assertRouteExists(t, got, http.MethodDelete, measuredBootPath+"/trusted-profile/:id")
			attestationPath := "/org/:orgName/" + cfg.GetAPIName()
			for _, route := range []struct {
				method string
				path   string
			}{
				{http.MethodPost, "/attestation/profile"},
				{http.MethodGet, "/attestation/profile"},
				{http.MethodGet, "/attestation/profile/:hardwareClass"},
				{http.MethodPatch, "/attestation/profile/:hardwareClass"},
				{http.MethodDelete, "/attestation/profile/:hardwareClass"},
				{http.MethodGet, "/attestation/coverage"},
				{http.MethodGet, "/attestation/job"},
				{http.MethodGet, "/attestation/job/:jobId"},
				{http.MethodPost, "/attestation/job/:jobId/action"},
				{http.MethodGet, "/attestation/status"},
				{http.MethodPost, "/machine/:id/attestation/job"},
				{http.MethodGet, "/machine/:id/attestation/status"},
			} {
				assertRouteExists(t, got, route.method, attestationPath+route.path)
			}
			credentialRotationPath := "/org/:orgName/" + cfg.GetAPIName() + "/credential/rotation"
			assertRouteExists(t, got, http.MethodPost, credentialRotationPath)
			assertRouteExists(t, got, http.MethodGet, credentialRotationPath)
			spectrumXPartitionPath := "/org/:orgName/" + cfg.GetAPIName() + "/spectrumx-partition"
			assertRouteExists(t, got, http.MethodPost, spectrumXPartitionPath)
			assertRouteExists(t, got, http.MethodGet, spectrumXPartitionPath)
			assertRouteExists(t, got, http.MethodGet, spectrumXPartitionPath+"/:id")
			assertRouteExists(t, got, http.MethodDelete, spectrumXPartitionPath+"/:id")
			dhcpOptionSetPath := "/org/:orgName/" + cfg.GetAPIName() + "/dhcp-option-set"
			assertRouteExists(t, got, http.MethodPost, dhcpOptionSetPath)
			assertRouteExists(t, got, http.MethodGet, dhcpOptionSetPath)
			assertRouteExists(t, got, http.MethodGet, dhcpOptionSetPath+"/:id")
			assertRouteExists(t, got, http.MethodPatch, dhcpOptionSetPath+"/:id")
			assertRouteExists(t, got, http.MethodDelete, dhcpOptionSetPath+"/:id")
			taskPath := "/org/:orgName/" + cfg.GetAPIName() + "/task"
			assertRouteExists(t, got, http.MethodGet, taskPath)
			assertRouteBefore(t, got, http.MethodGet, taskPath, http.MethodGet, taskPath+"/:id")
			automationPath := "/org/:orgName/" + cfg.GetAPIName() + "/task/automation"
			for _, path := range []string{"/rule", "/rule/binding", "/rule/rack/:rackId", "/rule/:ruleId", "/execution"} {
				assertRouteExists(t, got, http.MethodGet, automationPath+path)
			}
			assertRouteBefore(t, got, http.MethodGet, automationPath+"/rule/binding", http.MethodGet, automationPath+"/rule/:ruleId")
			assertRouteBefore(t, got, http.MethodGet, automationPath+"/rule/rack/:rackId", http.MethodGet, automationPath+"/rule/:ruleId")
			assertRouteExists(t, got, http.MethodPost, automationPath+"/rule")
			assertRouteExists(t, got, http.MethodPatch, automationPath+"/rule/:ruleId")
			assertRouteExists(t, got, http.MethodDelete, automationPath+"/rule/:ruleId")
			assertRouteExists(t, got, http.MethodPost, automationPath+"/rule/binding")
			assertRouteExists(t, got, http.MethodPatch, automationPath+"/rule/binding")
			assertRouteBefore(t, got, http.MethodPatch, automationPath+"/rule/binding", http.MethodPatch, automationPath+"/rule/:ruleId")
			assertRouteExists(t, got, http.MethodDelete, automationPath+"/rule/binding")
			for _, route := range got {
				assert.NotContains(t, route.Path, "/leakage/")
				assert.NotContains(t, route.Path, "/task/automation/execution/task")
				assert.NotContains(t, route.Path, "/task/automation/execution/pause")
				assert.NotContains(t, route.Path, "/task/automation/execution/resume")
			}
			tenantPath := "/org/:orgName/" + cfg.GetAPIName() + "/tenant"
			assertRouteExists(t, got, http.MethodGet, tenantPath+"/current/routing-profile")
			assertRouteExists(t, got, http.MethodGet, tenantPath+"/:id/routing-profile")
			assertRouteBefore(t, got, http.MethodGet, tenantPath+"/current/routing-profile", http.MethodGet, tenantPath+"/:id/routing-profile")
			assertRouteExists(t, got, http.MethodPatch, tenantPath+"/current/routing-profile")
			assertRouteExists(t, got, http.MethodPatch, tenantPath+"/:id/routing-profile")
			assertRouteBefore(t, got, http.MethodPatch, tenantPath+"/current/routing-profile", http.MethodPatch, tenantPath+"/:id/routing-profile")
			profileDefinitionsPath := "/org/:orgName/" + cfg.GetAPIName() + "/site/routing-profile"
			assertRouteExists(t, got, http.MethodGet, profileDefinitionsPath)
			assertRouteExists(t, got, http.MethodGet, profileDefinitionsPath+"/:profileName")
			for _, route := range got {
				if route.Method != http.MethodGet {
					continue
				}
				switch route.Path {
				case profileDefinitionsPath:
					assert.IsType(t, apiHandler.GetAllSiteRoutingProfileDefinitionHandler{}, route.Handler)
				case profileDefinitionsPath + "/:profileName":
					assert.IsType(t, apiHandler.GetSiteRoutingProfileDefinitionHandler{}, route.Handler)
				}
			}
			assertRouteBefore(t, got, http.MethodGet, profileDefinitionsPath, http.MethodGet, "/org/:orgName/"+cfg.GetAPIName()+"/site/:id")
			vpcRoutingProfilePath := "/org/:orgName/" + cfg.GetAPIName() + "/vpc/:id/routing-profile"
			assertRouteExists(t, got, http.MethodGet, vpcRoutingProfilePath)
			assertRouteExists(t, got, http.MethodPatch, vpcRoutingProfilePath)
			assertRouteExists(t, got, http.MethodPost, vpcRoutingProfilePath+"/release-inactive-vni")
			assertRouteExists(t, got, http.MethodGet, "/org/:orgName/"+cfg.GetAPIName()+"/interface")

			machineAdminPath := "/org/:orgName/" + cfg.GetAPIName() + "/machine/:id"
			dpuPath := "/org/:orgName/" + cfg.GetAPIName() + "/dpu"
			assertRouteExists(t, got, http.MethodGet, dpuPath)
			assertRouteExists(t, got, http.MethodGet, dpuPath+"/:id")
			assertRouteExists(t, got, http.MethodGet, dpuPath+"/:id/health-report")
			assertRouteExists(t, got, http.MethodPatch, dpuPath+"/:id/power")
			assertRouteExists(t, got, http.MethodPatch, machineAdminPath+"/bmc/reset")
			assertRouteExists(t, got, http.MethodPatch, machineAdminPath+"/chassis/:chassisId/reset")
			assertRouteExists(t, got, http.MethodPatch, machineAdminPath+"/dpu/reprovision")
			assertRouteExists(t, got, http.MethodGet, machineAdminPath+"/spectrumx-multiplane")
			assertRouteExists(t, got, http.MethodPatch, machineAdminPath+"/spectrumx-multiplane")
			assertRouteExists(t, got, http.MethodGet, machineAdminPath+"/health-report")
			assertRouteExists(t, got, http.MethodPut, machineAdminPath+"/health-report")
			assertRouteExists(t, got, http.MethodDelete, machineAdminPath+"/health-report/:source")
			assertRouteExists(t, got, http.MethodPatch, machineAdminPath+"/power")
			assertRouteExists(t, got, http.MethodPost, machineAdminPath+"/decommission")
			assertRouteExists(t, got, http.MethodPost, machineAdminPath+"/validation/run")
			assertRouteExists(t, got, http.MethodGet, machineAdminPath+"/validation/run")
			assertRouteExists(t, got, http.MethodGet, machineAdminPath+"/validation/result")

			siteMachineValidationPath := "/org/:orgName/" + cfg.GetAPIName() + "/site/:siteID/machine-validation/machine/:machineID"
			assertRouteExists(t, got, http.MethodGet, siteMachineValidationPath+"/runs")
			assertRouteExists(t, got, http.MethodGet, siteMachineValidationPath+"/results")

			expectedMachineBatchPath := "/org/:orgName/" + cfg.GetAPIName() + "/expected-machine/batch"
			assertRouteExists(t, got, http.MethodPost, expectedMachineBatchPath)
			assertRouteExists(t, got, http.MethodPatch, expectedMachineBatchPath)
			assertRouteBefore(t, got, http.MethodPatch, expectedMachineBatchPath, http.MethodPatch, "/org/:orgName/"+cfg.GetAPIName()+"/expected-machine/:id")
			expectedMachineLabelKeysPath := "/org/:orgName/" + cfg.GetAPIName() + "/expected-machine/label/key"
			expectedMachineLabelValuesPath := "/org/:orgName/" + cfg.GetAPIName() + "/expected-machine/label/key/:key/value"
			assertRouteExists(t, got, http.MethodGet, expectedMachineLabelKeysPath)
			assertRouteExists(t, got, http.MethodGet, expectedMachineLabelValuesPath)
			assertRouteBefore(t, got, http.MethodGet, expectedMachineLabelKeysPath, http.MethodGet, expectedMachineLabelValuesPath)
			assertRouteBefore(t, got, http.MethodGet, expectedMachineLabelValuesPath, http.MethodGet, "/org/:orgName/"+cfg.GetAPIName()+"/expected-machine/:id")

			machineLabelKeysPath := "/org/:orgName/" + cfg.GetAPIName() + "/machine/label/key"
			machineLabelValuesPath := "/org/:orgName/" + cfg.GetAPIName() + "/machine/label/key/:key/value"
			assertRouteExists(t, got, http.MethodGet, machineLabelKeysPath)
			assertRouteExists(t, got, http.MethodGet, machineLabelValuesPath)
			assertRouteBefore(t, got, http.MethodGet, machineLabelKeysPath, http.MethodGet, machineLabelValuesPath)
			assertRouteBefore(t, got, http.MethodGet, machineLabelValuesPath, http.MethodGet, machineAdminPath)

			ipxeTemplatePath := "/org/:orgName/" + cfg.GetAPIName() + "/ipxe-template"
			assertRouteExists(t, got, http.MethodGet, ipxeTemplatePath)
			assertRouteExists(t, got, http.MethodGet, ipxeTemplatePath+"/:id")

			domainPath := "/org/:orgName/" + cfg.GetAPIName() + "/domain/nvlink"
			assertRouteExists(t, got, http.MethodGet, domainPath)
			assertRouteExists(t, got, http.MethodGet, domainPath+"/:id")
			assertRouteExists(t, got, http.MethodDelete, domainPath+"/:id")
			assertRouteBefore(t, got, http.MethodPatch, domainPath+"/power", http.MethodGet, domainPath+"/:id")
			assertRouteBefore(t, got, http.MethodPatch, domainPath+"/firmware", http.MethodGet, domainPath+"/:id")
			assertRouteExists(t, got, http.MethodPatch, domainPath+"/power")
			assertRouteExists(t, got, http.MethodPatch, domainPath+"/firmware")
			assertRouteExists(t, got, http.MethodPatch, domainPath+"/:id/power")
			assertRouteExists(t, got, http.MethodPatch, domainPath+"/:id/firmware")

			dnsDomainPath := "/org/:orgName/" + cfg.GetAPIName() + "/domain/dns"
			assertRouteExists(t, got, http.MethodPost, dnsDomainPath)
			assertRouteExists(t, got, http.MethodGet, dnsDomainPath)
			assertRouteExists(t, got, http.MethodGet, dnsDomainPath+"/:id")
			assertRouteExists(t, got, http.MethodPatch, dnsDomainPath+"/:id")
			assertRouteExists(t, got, http.MethodDelete, dnsDomainPath+"/:id")

			skuPath := "/org/:orgName/" + cfg.GetAPIName() + "/sku"
			assertRouteExists(t, got, http.MethodPost, skuPath)
			assertRouteExists(t, got, http.MethodGet, skuPath)
			assertRouteExists(t, got, http.MethodGet, skuPath+"/:id")
			assertRouteExists(t, got, http.MethodPatch, skuPath+"/:id")
			assertRouteExists(t, got, http.MethodDelete, skuPath+"/:id")
			runPath := "/org/:orgName/" + cfg.GetAPIName() + "/task/run"

			assertRouteExists(t, got, http.MethodPost, runPath)
			assertRouteExists(t, got, http.MethodGet, runPath)
			assertRouteExists(t, got, http.MethodGet, runPath+"/:id")
			assertRouteExists(t, got, http.MethodGet, runPath+"/:id/target")
			assertRouteExists(t, got, http.MethodPost, runPath+"/:id/pause")
			assertRouteExists(t, got, http.MethodPost, runPath+"/:id/resume")
			assertRouteExists(t, got, http.MethodPost, runPath+"/:id/advance")
			assertRouteExists(t, got, http.MethodPost, runPath+"/:id/cancel")
		})
	}
}

func assertRouteExists(t *testing.T, routes []Route, method, path string) {
	t.Helper()

	for _, route := range routes {
		if route.Method == method && route.Path == path {
			return
		}
	}

	assert.Failf(t, "route not found", "missing %s %s", method, path)
}

func assertRouteBefore(t *testing.T, routes []Route, firstMethod, firstPath, secondMethod, secondPath string) {
	t.Helper()

	firstIndex := -1
	secondIndex := -1
	for i, route := range routes {
		if route.Method == firstMethod && route.Path == firstPath {
			firstIndex = i
		}
		if route.Method == secondMethod && route.Path == secondPath {
			secondIndex = i
		}
	}

	assert.NotEqual(t, -1, firstIndex, "missing %s %s", firstMethod, firstPath)
	assert.NotEqual(t, -1, secondIndex, "missing %s %s", secondMethod, secondPath)
	assert.Less(t, firstIndex, secondIndex, "%s %s must be registered before %s %s", firstMethod, firstPath, secondMethod, secondPath)
}

// TestNewWellKnownRoutes guards the unauthenticated .well-known/* surface
// returned by NewWellKnownRoutes. These routes are mounted on the root echo
// (before the versioned auth middleware in server.go) so that JWT verifiers
// without credentials can fetch JWKS / OIDC discovery; any drift in the count
// or path shape of this set is security-relevant and must fail loudly.
func TestNewWellKnownRoutes(t *testing.T) {
	cfg := common.GetTestConfig()
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)

	got := NewWellKnownRoutes(&cdb.Session{}, scp, cfg)

	wantPaths := map[string]string{
		"/org/:orgName/" + cfg.GetAPIName() + "/site/:siteID/.well-known/jwks.json":            "GET",
		"/org/:orgName/" + cfg.GetAPIName() + "/site/:siteID/.well-known/openid-configuration": "GET",
		"/org/:orgName/" + cfg.GetAPIName() + "/site/:siteID/.well-known/spiffe/jwks.json":     "GET",
	}

	assert.Equal(t, len(wantPaths), len(got))

	gotByPath := make(map[string]string, len(got))
	for _, r := range got {
		gotByPath[r.Path] = r.Method
	}
	for path, method := range wantPaths {
		assert.Equal(t, method, gotByPath[path], "well-known route %s missing or wrong method", path)
	}
}
