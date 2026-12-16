// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"encoding/json"
	"fmt"
	"strings"
	"testing"
	"time"

	validation "github.com/go-ozzo/ozzo-validation/v4"
	"github.com/google/uuid"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"

	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

func TestAPIDpuExtensionServiceObservabilityConfigPrometheus_Validate(t *testing.T) {
	for _, tc := range []struct {
		name     string
		endpoint string
		wantErr  bool
	}{
		{name: "IPv6", endpoint: "[::1]:9090"},
		{name: "IPv4", endpoint: "192.0.2.10:9090"},
		{name: "fully qualified hostname", endpoint: "metrics.example.com:9090"},
		{name: "hostname", endpoint: "localhost:9090"},
		{name: "quoted target", endpoint: "[::1]:9090'", wantErr: true},
		{name: "newline", endpoint: "[::1]:9090\n", wantErr: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			config := APIDpuExtensionServiceObservabilityConfigPrometheus{
				Endpoint: tc.endpoint, ScrapeIntervalSeconds: 30,
			}
			err := config.Validate()
			if tc.wantErr {
				require.Error(t, err)
				return
			}
			require.NoError(t, err)
		})
	}
}

// TestAPIDpuExtensionServiceCreateRequest_Validate verifies valid service definitions pass and invalid fields return validation errors so unsupported requests can be rejected.
func TestAPIDpuExtensionServiceCreateRequest_Validate(t *testing.T) {
	validUUID := uuid.New().String()

	// Keep the chart data valid so these cases isolate service type and deployment type.
	for _, tc := range []struct {
		name           string
		serviceType    string
		deploymentType *string
		data           string
	}{
		// Pod services have no DPF service-facing interface configuration.
		{name: "Pod rejects service VPC interfaces", serviceType: DpuExtensionServiceTypeKubernetesPod,
			data: "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest"},
		// Baseline services deploy without an instance attachment carrying service VPC IDs.
		{name: "baseline rejects service VPC interfaces", serviceType: DpuExtensionServiceTypeDpfHelmChart,
			deploymentType: cutil.GetPtr(cdbm.DpuExtensionServiceDeploymentTypeBaseline),
			data:           `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false}}`},
	} {
		t.Run(tc.name, func(t *testing.T) {
			// Supply a supported address family so the unsupported service configuration drives rejection.
			request := APIDpuExtensionServiceCreateRequest{
				Name: "service-vpc", ServiceType: tc.serviceType, DeploymentType: tc.deploymentType,
				SiteID: validUUID, Data: tc.data,
				ServiceVpcInterfaces: APIServiceVpcInterfaceRequirements{{AddressFamily: cdbm.ServiceVpcAddressFamilyIPv4}},
			}

			// Verify the interface field owns the validation failure.
			var fields validation.Errors
			require.ErrorAs(t, request.Validate(), &fields)
			require.Contains(t, fields, "serviceVpcInterfaces")
		})
	}

	tests := []struct {
		desc                    string
		obj                     APIDpuExtensionServiceCreateRequest
		expectErr               bool
		expectedValidationField string
		expectedValidationError string
	}{
		// Keep the Helm request valid apart from its family to prove create invokes element validation.
		{
			desc: "error when service VPC address family is unsupported",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:                 "test-service",
				ServiceType:          DpuExtensionServiceTypeDpfHelmChart,
				DpuTarget:            cutil.GetPtr(DpuExtensionServiceDpuTargetAllActive),
				SiteID:               validUUID,
				Data:                 `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false}}`,
				ServiceVpcInterfaces: APIServiceVpcInterfaceRequirements{{AddressFamily: "DualStack"}}, // Exercise a family outside the supported enum.
			},
			expectErr:               true,
			expectedValidationField: "serviceVpcInterfaces",
		},
		// Supply valid families on a valid Helm request so create must enforce the list limit.
		{
			desc: "error when service VPC interface count exceeds the limit",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				DpuTarget:   cutil.GetPtr(DpuExtensionServiceDpuTargetAllActive),
				SiteID:      validUUID,
				Data:        `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false}}`,
				ServiceVpcInterfaces: APIServiceVpcInterfaceRequirements{ // Exceed the list limit while keeping both elements valid.
					{AddressFamily: cdbm.ServiceVpcAddressFamilyIPv4},
					{AddressFamily: cdbm.ServiceVpcAddressFamilyIPv6},
				},
			},
			expectErr:               true,
			expectedValidationField: "serviceVpcInterfaces",
		},
		{
			desc: "ok when only required fields are provided",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
			},
			expectErr: false,
		},
		{
			desc: "error when data exceeds the Core size limit",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        strings.Repeat("a", DpuExtensionServiceMaxDataBytes+1),
			},
			expectErr: true,
		},
		{
			desc: "ok when all fields are provided",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				Description: cutil.GetPtr("test description"),
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
			},
			expectErr: false,
		},
		{
			desc: "error when Kubernetes Pod data is not a Pod specification",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "kind: Deployment",
			},
			expectErr: true,
		},
		{
			desc: "ok when DPF Helm chart data is valid",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				DpuTarget:   cutil.GetPtr(DpuExtensionServiceDpuTargetAllActive),
				SiteID:      validUUID,
				Data:        `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false,"spiffe":{}}}`,
			},
			expectErr: false,
		},
		// Baseline placement is independent of instance-scoped target selection.
		{
			desc: "ok when baseline Helm service has no target",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:           "baseline-test",
				ServiceType:    DpuExtensionServiceTypeDpfHelmChart,
				DeploymentType: cutil.GetPtr("Baseline"),
				SiteID:         validUUID,
				Data:           `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false}}`,
			},
		},
		// Even All is host-scoped and conflicts with baseline placement.
		{
			desc: "error when baseline has an instance target",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:           "baseline-test",
				ServiceType:    DpuExtensionServiceTypeDpfHelmChart,
				DeploymentType: cutil.GetPtr("Baseline"),
				SiteID:         validUUID,
				Data:           `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false}}`,
				DpuTarget:      cutil.GetPtr("All"),
			},
			expectErr:               true,
			expectedValidationField: "dpuTarget",
		},
		// Pod delivery cannot implement baseline deployment.
		{
			desc: "error when baseline is used for Pod services",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:           "baseline-test",
				ServiceType:    DpuExtensionServiceTypeKubernetesPod,
				DeploymentType: cutil.GetPtr("Baseline"),
				SiteID:         validUUID,
				Data:           `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false}}`,
			},
			expectErr:               true,
			expectedValidationField: "deploymentType",
		},
		// Unknown policies must not silently fall back to attachment-based deployment.
		{
			desc: "error when deployment type is unknown",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:           "baseline-test",
				ServiceType:    DpuExtensionServiceTypeDpfHelmChart,
				DeploymentType: cutil.GetPtr("Unknown"),
				SiteID:         validUUID,
				Data:           `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false}}`,
				DpuTarget:      cutil.GetPtr("All"),
			},
			expectErr:               true,
			expectedValidationField: "deploymentType",
		},
		// An empty string is invalid; only omission or null selects the default.
		{
			desc: "error when deployment type is explicitly empty",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:           "baseline-test",
				ServiceType:    DpuExtensionServiceTypeDpfHelmChart,
				DeploymentType: cutil.GetPtr(""),
				SiteID:         validUUID,
				Data:           `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false}}`,
				DpuTarget:      cutil.GetPtr("All"),
			},
			expectErr:               true,
			expectedValidationField: "deploymentType",
		},
		// Omitting the service ID is rejected before the request reaches Core.
		{
			desc: "error when DPF Helm chart service ID is omitted",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				DpuTarget:   cutil.GetPtr(DpuExtensionServiceDpuTargetAllActive),
				SiteID:      validUUID,
				Data:        `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","deployInCluster":false,"security":{"privileged":false}}`,
			},
			expectErr: true,
		},
		// An explicitly empty service ID is rejected.
		{
			desc: "error when DPF Helm chart service ID is empty",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				DpuTarget:   cutil.GetPtr(DpuExtensionServiceDpuTargetAllActive),
				SiteID:      validUUID,
				Data:        `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"","deployInCluster":false,"security":{"privileged":false}}`,
			},
			expectErr: true,
		},
		// The deployment location must be explicit even though DPF treats omission as false.
		{
			desc: "error when DPF Helm chart omits deployInCluster",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				DpuTarget:   cutil.GetPtr(DpuExtensionServiceDpuTargetAllActive),
				SiteID:      validUUID,
				Data:        `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","security":{"privileged":false}}`,
			},
			expectErr: true,
		},
		// Host-cluster deployment is outside the NICo extension-service contract.
		{
			desc: "error when DPF Helm chart deploys in the host cluster",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				DpuTarget:   cutil.GetPtr(DpuExtensionServiceDpuTargetAllActive),
				SiteID:      validUUID,
				Data:        `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":true,"security":{"privileged":false}}`,
			},
			expectErr: true,
		},
		// An explicit null lets the namespace default.
		{
			desc: "ok when DPF Helm chart namespace is null",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				DpuTarget:   cutil.GetPtr(DpuExtensionServiceDpuTargetAllActive),
				SiteID:      validUUID,
				Data:        `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false},"namespace":null}`,
			},
		},
		// The longest valid label may start with a digit.
		{
			desc: "ok when DPF Helm chart namespace is a 63-character label starting with a digit",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				DpuTarget:   cutil.GetPtr(DpuExtensionServiceDpuTargetAllActive),
				SiteID:      validUUID,
				Data:        fmt.Sprintf(`{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false},"namespace":%q}`, "1-"+strings.Repeat("a", 61)),
			},
		},
		// A supplied namespace must contain at least one character.
		{
			desc: "error when DPF Helm chart namespace is empty",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				DpuTarget:   cutil.GetPtr(DpuExtensionServiceDpuTargetAllActive),
				SiteID:      validUUID,
				Data:        `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false},"namespace":""}`,
			},
			expectErr: true,
		},
		// A DNS subdomain with a period is invalid as a namespace label.
		{
			desc: "error when DPF Helm chart namespace contains a period",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				DpuTarget:   cutil.GetPtr(DpuExtensionServiceDpuTargetAllActive),
				SiteID:      validUUID,
				Data:        `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false},"namespace":"tenant.workloads"}`,
			},
			expectErr: true,
		},
		// The final character must be alphanumeric even though internal hyphens are allowed.
		{
			desc: "error when DPF Helm chart namespace ends with a hyphen",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				DpuTarget:   cutil.GetPtr(DpuExtensionServiceDpuTargetAllActive),
				SiteID:      validUUID,
				Data:        `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false},"namespace":"tenant-"}`,
			},
			expectErr: true,
		},
		// An otherwise valid label must fit the namespace length limit.
		{
			desc: "error when DPF Helm chart namespace is a 64-character label",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				DpuTarget:   cutil.GetPtr(DpuExtensionServiceDpuTargetAllActive),
				SiteID:      validUUID,
				Data:        fmt.Sprintf(`{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false},"namespace":%q}`, strings.Repeat("a", 64)),
			},
			expectErr: true,
		},
		// A fully populated object proves REST accepts DPF's integer resource form alongside string quantities.
		{
			desc: "ok when DPF Helm chart has a typed daemon set",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				DpuTarget:   cutil.GetPtr(DpuExtensionServiceDpuTargetAllActive),
				SiteID:      validUUID,
				Data:        `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false},"serviceDaemonSet":{"labels":{"app.kubernetes.io/name":"storage"},"annotations":{"example.com/owner":"tenant"},"resources":{"nvidia.com/bf_sf":1,"memory":"500Mi"},"updateStrategy":{"type":"RollingUpdate","rollingUpdate":{"maxSurge":"25%","maxUnavailable":0}}}}`,
			},
			expectErr: false,
		},
		// Known fields still reject incompatible JSON types at the REST boundary.
		{
			desc: "error when DPF Helm chart labels are not an object",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				DpuTarget:   cutil.GetPtr(DpuExtensionServiceDpuTargetAllActive),
				SiteID:      validUUID,
				Data:        `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false},"serviceDaemonSet":{"labels":[]}}`,
			},
			expectErr: true,
		},
		// A Helm registration must identify its immutable placement policy before reaching Core.
		{
			desc: "error when DPF Helm chart omits DPU target",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				SiteID:      validUUID,
				Data:        `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false}}`,
			},
			expectErr:               true,
			expectedValidationField: "dpuTarget",
			expectedValidationError: "must be specified for `DpfHelmChart` services",
		},
		// A present but empty target must not bypass the enum validator's empty-value behavior.
		{
			desc: "error when DPF Helm chart DPU target is empty",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				DpuTarget:   cutil.GetPtr(""),
				SiteID:      validUUID,
				Data:        `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false}}`,
			},
			expectErr:               true,
			expectedValidationField: "dpuTarget",
			expectedValidationError: "must be specified for `DpfHelmChart` services",
		},
		// An unknown target must report the supported public API values rather than Core enum names.
		{
			desc: "error when DPF Helm chart DPU target is invalid",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				DpuTarget:   cutil.GetPtr("invalid"),
				SiteID:      validUUID,
				Data:        `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false}}`,
			},
			expectErr:               true,
			expectedValidationField: "dpuTarget",
			expectedValidationError: "must be one of `Primary`, `AllActive`, or `All`",
		},
		// Kubernetes Pod services must reject the Helm-only placement policy before dispatch.
		{
			desc: "error when Kubernetes Pod specifies DPU target",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				DpuTarget:   cutil.GetPtr(DpuExtensionServiceDpuTargetPrimary),
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
			},
			expectErr:               true,
			expectedValidationField: "dpuTarget",
			expectedValidationError: "cannot be specified for `KubernetesPod` services",
		},
		{
			desc: "error when DPF Helm chart data is not a chart object",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod",
			},
			expectErr: true,
		},
		{
			desc: "error when DPF Helm chart repoURL scheme is not supported",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				SiteID:      validUUID,
				Data:        `{"repoURL":"http://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false}}`,
			},
			expectErr: true,
		},
		{
			desc: "error when DPF Helm chart omits security.privileged",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				SiteID:      validUUID,
				Data:        `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false}`,
			},
			expectErr: true,
		},
		{
			desc: "ok when DPF Helm chart SPIFFE configuration is present",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				DpuTarget:   cutil.GetPtr(DpuExtensionServiceDpuTargetAllActive),
				SiteID:      validUUID,
				Data:        `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false,"spiffe":{}}}`,
			},
			expectErr: false,
		},
		{
			desc: "error when DPF Helm chart values set the reserved node selector",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				SiteID:      validUUID,
				Data:        `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":true},"values":{"serviceDaemonSet":{"nodeSelector":{}}}}`,
			},
			expectErr: true,
		},
		{
			desc: "error when DPF Helm chart request carries credentials",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				SiteID:      validUUID,
				Data:        `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false}}`,
				Credentials: &APIDpuExtensionServiceCredentials{
					RegistryURL: "https://registry.hub.docker.com",
					Username:    cutil.GetPtr("testuser"),
					Password:    cutil.GetPtr("testpass"),
				},
			},
			expectErr: true,
		},
		{
			desc: "error when DPF Helm chart request carries observability",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				SiteID:      validUUID,
				Data:        `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false}}`,
				Observability: &APIDpuExtensionServiceObservability{
					Configs: []APIDpuExtensionServiceObservabilityConfig{},
				},
			},
			expectErr: true,
		},
		{
			desc: "ok when credentials are provided",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
				Credentials: &APIDpuExtensionServiceCredentials{
					RegistryURL: "https://registry.hub.docker.com",
					Username:    cutil.GetPtr("testuser"),
					Password:    cutil.GetPtr("testpass"),
				},
			},
			expectErr: false,
		},
		{
			desc: "ok when observability is provided",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
				Observability: &APIDpuExtensionServiceObservability{
					Configs: []APIDpuExtensionServiceObservabilityConfig{
						{
							Prometheus: &APIDpuExtensionServiceObservabilityConfigPrometheus{
								ScrapeIntervalSeconds: 30,
								Endpoint:              "busybox:9090",
							},
						},
					},
				},
			},
			expectErr: false,
		},
		{
			desc: "ok when observability is provided as an empty config list",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
				Observability: &APIDpuExtensionServiceObservability{
					Configs: []APIDpuExtensionServiceObservabilityConfig{},
				},
			},
			expectErr: false,
		},
		{
			desc: "error when name is missing",
			obj: APIDpuExtensionServiceCreateRequest{
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
			},
			expectErr: true,
		},
		{
			desc: "error when name is too short",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "t",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
			},
			expectErr: true,
		},
		{
			desc: "error when name is too long",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        strings.Repeat("a", 257),
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
			},
			expectErr: true,
		},
		{
			desc: "error when name has invalid characters",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        " test_service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
			},
			expectErr: true,
		},
		{
			desc: "error when serviceType is missing",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:   "test-service",
				SiteID: validUUID,
				Data:   "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
			},
			expectErr: true,
		},
		{
			desc: "error when serviceType is invalid",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: "InvalidType",
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
			},
			expectErr: true,
		},
		{
			desc: "error when siteId is missing",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
			},
			expectErr: true,
		},
		{
			desc: "error when siteId is not a valid UUID",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      "invalid-uuid",
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
			},
			expectErr: true,
		},
		{
			desc: "error when data is missing",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
			},
			expectErr: true,
		},
		{
			desc: "error when credentials are invalid - missing username",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
				Credentials: &APIDpuExtensionServiceCredentials{
					RegistryURL: "https://registry.hub.docker.com",
					Password:    cutil.GetPtr("testpass"),
				},
			},
			expectErr: true,
		},
		{
			desc: "error when credentials are invalid - missing password",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
				Credentials: &APIDpuExtensionServiceCredentials{
					RegistryURL: "https://registry.hub.docker.com",
					Username:    cutil.GetPtr("testuser"),
				},
			},
			expectErr: true,
		},
		{
			desc: "error when credentials have invalid registry URL",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
				Credentials: &APIDpuExtensionServiceCredentials{
					RegistryURL: "not-a-valid-url",
					Username:    cutil.GetPtr("testuser"),
					Password:    cutil.GetPtr("testpass"),
				},
			},
			expectErr: true,
		},
		{
			desc: "ok when observability configs contain different oneof variants across entries",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
				Observability: &APIDpuExtensionServiceObservability{
					Configs: []APIDpuExtensionServiceObservabilityConfig{
						{
							Prometheus: &APIDpuExtensionServiceObservabilityConfigPrometheus{
								ScrapeIntervalSeconds: 30,
								Endpoint:              "busybox:9090",
							},
						},
						{
							Logging: &APIDpuExtensionServiceObservabilityConfigLogging{
								Path: "/var/log/busybox.log",
							},
						},
					},
				},
			},
			expectErr: false,
		},
		{
			desc: "error when a single observability config contains both prometheus and logging",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
				Observability: &APIDpuExtensionServiceObservability{
					Configs: []APIDpuExtensionServiceObservabilityConfig{
						{
							Prometheus: &APIDpuExtensionServiceObservabilityConfigPrometheus{
								ScrapeIntervalSeconds: 30,
								Endpoint:              "busybox:9090",
							},
							Logging: &APIDpuExtensionServiceObservabilityConfigLogging{
								Path: "/var/log/busybox.log",
							},
						},
					},
				},
			},
			expectErr: true,
		},
		{
			desc: "error when observability contains too many configs",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
				Observability: &APIDpuExtensionServiceObservability{
					Configs: func() []APIDpuExtensionServiceObservabilityConfig {
						configs := make([]APIDpuExtensionServiceObservabilityConfig, DpuExtensionServiceMaxObservabilityConfigs+1)
						for i := range configs {
							configs[i] = APIDpuExtensionServiceObservabilityConfig{
								Prometheus: &APIDpuExtensionServiceObservabilityConfigPrometheus{
									ScrapeIntervalSeconds: 30,
									Endpoint:              "busybox:9090",
								},
							}
						}
						return configs
					}(),
				},
			},
			expectErr: true,
		},
		{
			desc: "error when observability config name is too long",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
				Observability: &APIDpuExtensionServiceObservability{
					Configs: []APIDpuExtensionServiceObservabilityConfig{
						{
							Name: cutil.GetPtr(strings.Repeat("a", DpuExtensionServiceMaxObservabilityConfigNameLength+1)),
							Prometheus: &APIDpuExtensionServiceObservabilityConfigPrometheus{
								ScrapeIntervalSeconds: 30,
								Endpoint:              "busybox:9090",
							},
						},
					},
				},
			},
			expectErr: true,
		},
		{
			desc: "error when observability config name is empty",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
				Observability: &APIDpuExtensionServiceObservability{
					Configs: []APIDpuExtensionServiceObservabilityConfig{
						{
							Name: cutil.GetPtr(""),
							Prometheus: &APIDpuExtensionServiceObservabilityConfigPrometheus{
								ScrapeIntervalSeconds: 30,
								Endpoint:              "busybox:9090",
							},
						},
					},
				},
			},
			expectErr: true,
		},
		{
			desc: "error when observability config name is whitespace only",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
				Observability: &APIDpuExtensionServiceObservability{
					Configs: []APIDpuExtensionServiceObservabilityConfig{
						{
							Name: cutil.GetPtr("   "),
							Prometheus: &APIDpuExtensionServiceObservabilityConfigPrometheus{
								ScrapeIntervalSeconds: 30,
								Endpoint:              "busybox:9090",
							},
						},
					},
				},
			},
			expectErr: true,
		},
		{
			desc: "error when observability prometheus scrapeIntervalSeconds is zero",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
				Observability: &APIDpuExtensionServiceObservability{
					Configs: []APIDpuExtensionServiceObservabilityConfig{
						{
							Prometheus: &APIDpuExtensionServiceObservabilityConfigPrometheus{
								ScrapeIntervalSeconds: 0,
								Endpoint:              "busybox:9090",
							},
						},
					},
				},
			},
			expectErr: true,
		},
		{
			desc: "error when observability endpoint contains invalid characters",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
				Observability: &APIDpuExtensionServiceObservability{
					Configs: []APIDpuExtensionServiceObservabilityConfig{
						{
							Prometheus: &APIDpuExtensionServiceObservabilityConfigPrometheus{
								ScrapeIntervalSeconds: 30,
								Endpoint:              "http://busybox:9090/metrics",
							},
						},
					},
				},
			},
			expectErr: true,
		},
		{
			desc: "error when observability path contains invalid characters",
			obj: APIDpuExtensionServiceCreateRequest{
				Name:        "test-service",
				ServiceType: DpuExtensionServiceTypeKubernetesPod,
				SiteID:      validUUID,
				Data:        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: test\nspec:\n  containers:\n  - name: test\n    image: test:latest",
				Observability: &APIDpuExtensionServiceObservability{
					Configs: []APIDpuExtensionServiceObservabilityConfig{
						{
							Logging: &APIDpuExtensionServiceObservabilityConfigLogging{
								Path: "/var/log/busybox$.log",
							},
						},
					},
				},
			},
			expectErr: true,
		},
	}
	for _, tc := range tests {
		t.Run(tc.desc, func(t *testing.T) {
			// Validate the complete request so nested interface rules run through the DTO.
			err := tc.obj.Validate()

			// Attribute invalid fields explicitly so unrelated errors cannot satisfy the rejection cases.
			assert.Equal(t, tc.expectErr, err != nil)
			if tc.expectedValidationField != "" {
				var fieldErrors validation.Errors
				require.ErrorAs(t, err, &fieldErrors)
				require.Contains(t, fieldErrors, tc.expectedValidationField)
				if tc.expectedValidationError != "" {
					assert.EqualError(t, fieldErrors[tc.expectedValidationField], tc.expectedValidationError)
				}
			}
			if err != nil {
				fmt.Println(err.Error())
			}
		})
	}
}

// TestAPIDpuExtensionServiceUpdateRequest_Validate verifies valid updates pass and invalid supplied fields return validation errors so malformed replacements can be rejected.
func TestAPIDpuExtensionServiceUpdateRequest_Validate(t *testing.T) {
	tests := []struct {
		desc                    string
		obj                     APIDpuExtensionServiceUpdateRequest
		expectErr               bool
		expectedValidationField string
	}{
		// Omit unrelated PATCH fields so an invalid family isolates update's nested element validation.
		{
			desc: "error when service VPC address family is unsupported",
			obj: APIDpuExtensionServiceUpdateRequest{
				ServiceVpcInterfaces: APIServiceVpcInterfaceRequirements{{AddressFamily: "DualStack"}}, // Exercise a family outside the supported enum.
			},
			expectErr:               true,
			expectedValidationField: "serviceVpcInterfaces",
		},
		// Keep both families valid so update must enforce the complete replacement list's count limit.
		{
			desc: "error when service VPC interface count exceeds the limit",
			obj: APIDpuExtensionServiceUpdateRequest{
				ServiceVpcInterfaces: APIServiceVpcInterfaceRequirements{ // Exceed the list limit while keeping both elements valid.
					{AddressFamily: cdbm.ServiceVpcAddressFamilyIPv4},
					{AddressFamily: cdbm.ServiceVpcAddressFamilyIPv6},
				},
			},
			expectErr:               true,
			expectedValidationField: "serviceVpcInterfaces",
		},
		{
			desc: "ok when name is updated",
			obj: APIDpuExtensionServiceUpdateRequest{
				Name: cutil.GetPtr("updated-name"),
			},
			expectErr: false,
		},
		{
			desc: "error when data exceeds the Core size limit",
			obj: APIDpuExtensionServiceUpdateRequest{
				Data: cutil.GetPtr(strings.Repeat("a", DpuExtensionServiceMaxDataBytes+1)),
			},
			expectErr: true,
		},
		{
			desc: "ok when description is updated",
			obj: APIDpuExtensionServiceUpdateRequest{
				Description: cutil.GetPtr("updated description"),
			},
			expectErr: false,
		},
		{
			desc: "ok when data is updated",
			obj: APIDpuExtensionServiceUpdateRequest{
				Data: cutil.GetPtr("apiVersion: v1\nkind: Pod\nmetadata:\n  name: updated"),
			},
			expectErr: false,
		},
		{
			desc: "ok when all fields are updated",
			obj: APIDpuExtensionServiceUpdateRequest{
				Name:        cutil.GetPtr("updated-name"),
				Description: cutil.GetPtr("updated description"),
				Data:        cutil.GetPtr("apiVersion: v1\nkind: Pod\nmetadata:\n  name: updated"),
			},
			expectErr: false,
		},
		{
			desc: "ok when credentials are updated",
			obj: APIDpuExtensionServiceUpdateRequest{
				Credentials: &APIDpuExtensionServiceCredentials{
					RegistryURL: "https://registry.hub.docker.com",
					Username:    cutil.GetPtr("newuser"),
					Password:    cutil.GetPtr("newpass"),
				},
			},
			expectErr: false,
		},
		{
			desc: "ok when observability is updated",
			obj: APIDpuExtensionServiceUpdateRequest{
				Observability: &APIDpuExtensionServiceObservability{
					Configs: []APIDpuExtensionServiceObservabilityConfig{
						{
							Logging: &APIDpuExtensionServiceObservabilityConfigLogging{
								Path: "/var/log/busybox.log",
							},
						},
					},
				},
			},
			expectErr: false,
		},
		{
			desc: "ok when observability is updated to an empty config list",
			obj: APIDpuExtensionServiceUpdateRequest{
				Observability: &APIDpuExtensionServiceObservability{
					Configs: []APIDpuExtensionServiceObservabilityConfig{},
				},
			},
			expectErr: false,
		},
		{
			desc: "error when name is empty string",
			obj: APIDpuExtensionServiceUpdateRequest{
				Name: cutil.GetPtr(""),
			},
			expectErr: true,
		},
		{
			desc: "error when name is too short",
			obj: APIDpuExtensionServiceUpdateRequest{
				Name: cutil.GetPtr("t"),
			},
			expectErr: true,
		},
		{
			desc: "error when name is too long",
			obj: APIDpuExtensionServiceUpdateRequest{
				Name: cutil.GetPtr(strings.Repeat("a", 257)),
			},
			expectErr: true,
		},
		{
			desc: "error when name has invalid characters",
			obj: APIDpuExtensionServiceUpdateRequest{
				Name: cutil.GetPtr(" test_service"),
			},
			expectErr: true,
		},
		{
			desc: "error when credentials are invalid - missing username",
			obj: APIDpuExtensionServiceUpdateRequest{
				Credentials: &APIDpuExtensionServiceCredentials{
					RegistryURL: "https://registry.hub.docker.com",
					Password:    cutil.GetPtr("testpass"),
				},
			},
			expectErr: true,
		},
		{
			desc: "error when credentials are invalid - missing password",
			obj: APIDpuExtensionServiceUpdateRequest{
				Credentials: &APIDpuExtensionServiceCredentials{
					RegistryURL: "https://registry.hub.docker.com",
					Username:    cutil.GetPtr("testuser"),
				},
			},
			expectErr: true,
		},
		{
			desc: "error when credentials have invalid registry URL",
			obj: APIDpuExtensionServiceUpdateRequest{
				Credentials: &APIDpuExtensionServiceCredentials{
					RegistryURL: "not-a-valid-url",
					Username:    cutil.GetPtr("testuser"),
					Password:    cutil.GetPtr("testpass"),
				},
			},
			expectErr: true,
		},
		{
			desc: "error when observability is missing config type",
			obj: APIDpuExtensionServiceUpdateRequest{
				Observability: &APIDpuExtensionServiceObservability{
					Configs: []APIDpuExtensionServiceObservabilityConfig{{}},
				},
			},
			expectErr: true,
		},
	}
	for _, tc := range tests {
		t.Run(tc.desc, func(t *testing.T) {
			// Validate the complete request so nested interface rules run through the DTO.
			err := tc.obj.Validate()

			// Attribute invalid fields explicitly so unrelated errors cannot satisfy the rejection cases.
			assert.Equal(t, tc.expectErr, err != nil)
			if tc.expectedValidationField != "" {
				var fieldErrors validation.Errors
				require.ErrorAs(t, err, &fieldErrors)
				require.Contains(t, fieldErrors, tc.expectedValidationField)
			}
			if err != nil {
				fmt.Println(err.Error())
			}
		})
	}
}

func TestAPIDpuExtensionServiceCredentials_Validate(t *testing.T) {
	tests := []struct {
		desc      string
		obj       APIDpuExtensionServiceCredentials
		expectErr bool
	}{
		{
			desc: "ok when all fields are provided with valid values",
			obj: APIDpuExtensionServiceCredentials{
				RegistryURL: "https://registry.hub.docker.com",
				Username:    cutil.GetPtr("testuser"),
				Password:    cutil.GetPtr("testpass"),
			},
			expectErr: false,
		},
		{
			desc: "ok with different valid registry URL",
			obj: APIDpuExtensionServiceCredentials{
				RegistryURL: "https://nvcr.io",
				Username:    cutil.GetPtr("$oauthtoken"),
				Password:    cutil.GetPtr("secret-token"),
			},
			expectErr: false,
		},
		{
			desc: "error when registry URL is missing",
			obj: APIDpuExtensionServiceCredentials{
				Username: cutil.GetPtr("testuser"),
				Password: cutil.GetPtr("testpass"),
			},
			expectErr: true,
		},
		{
			desc: "error when registry URL is invalid",
			obj: APIDpuExtensionServiceCredentials{
				RegistryURL: "not-a-valid-url",
				Username:    cutil.GetPtr("testuser"),
				Password:    cutil.GetPtr("testpass"),
			},
			expectErr: true,
		},
		{
			desc: "error when username is missing",
			obj: APIDpuExtensionServiceCredentials{
				RegistryURL: "https://registry.hub.docker.com",
				Password:    cutil.GetPtr("testpass"),
			},
			expectErr: true,
		},
		{
			desc: "error when password is missing",
			obj: APIDpuExtensionServiceCredentials{
				RegistryURL: "https://registry.hub.docker.com",
				Username:    cutil.GetPtr("testuser"),
			},
			expectErr: true,
		},
		{
			desc: "error when both username and password are missing",
			obj: APIDpuExtensionServiceCredentials{
				RegistryURL: "https://registry.hub.docker.com",
			},
			expectErr: true,
		},
	}
	for _, tc := range tests {
		t.Run(tc.desc, func(t *testing.T) {
			err := tc.obj.Validate()
			assert.Equal(t, tc.expectErr, err != nil)
			if err != nil {
				fmt.Println(err.Error())
			}
		})
	}
}

// TestNewAPIDpuExtensionService verifies cached fields reach REST responses so
// placement intent remains visible when reading a registration.
func TestNewAPIDpuExtensionService(t *testing.T) {
	obsName := "busybox-metrics"
	dbdes := &cdbm.DpuExtensionService{
		ID:             uuid.New(),
		Name:           "test-service",
		DeploymentType: cdbm.DpuExtensionServiceDeploymentTypeBaseline,
		ServiceType:    "test-type",
		Version:        cutil.GetPtr("v1"),
		VersionInfo: &cdbm.DpuExtensionServiceVersionInfo{
			Version:        "v1",
			Data:           "apiVersion: v1\nkind: Pod",
			HasCredentials: true,
			Created:        time.Now(),
			Observability: &cdbm.DpuExtensionServiceObservability{
				DpuExtensionServiceObservability: &corev1.DpuExtensionServiceObservability{
					Configs: []*corev1.DpuExtensionServiceObservabilityConfig{
						{
							Name: &obsName,
							Config: &corev1.DpuExtensionServiceObservabilityConfig_Prometheus{
								Prometheus: &corev1.DpuExtensionServiceObservabilityConfigPrometheus{
									ScrapeIntervalSeconds: 30,
									Endpoint:              "busybox:9090",
								},
							},
						},
					},
				},
			},
		},
		Status:  cdbm.DpuExtensionServiceStatusReady,
		Created: time.Now(),
		Updated: time.Now(),
	}

	dbdesds := []cdbm.StatusDetail{
		{
			ID:       uuid.New(),
			EntityID: dbdes.ID.String(),
			Status:   dbdes.Status,
			Created:  time.Now(),
			Updated:  time.Now(),
		},
	}

	tests := []struct {
		desc    string
		dbdes   *cdbm.DpuExtensionService
		dbdesds []cdbm.StatusDetail
	}{
		{
			desc:    "ok when all required fields are provided",
			dbdes:   dbdes,
			dbdesds: dbdesds,
		},
	}

	for _, tc := range tests {
		t.Run(tc.desc, func(t *testing.T) {
			ades := NewAPIDpuExtensionService(tc.dbdes, tc.dbdesds)
			assert.Equal(t, tc.dbdes.ID.String(), ades.ID)
			assert.Equal(t, tc.dbdes.Name, ades.Name)
			assert.Equal(t, tc.dbdes.ServiceType, ades.ServiceType)
			assert.Equal(t, tc.dbdes.DeploymentType, ades.DeploymentType)
			assert.Equal(t, tc.dbdes.SiteID.String(), ades.SiteID)
			assert.Equal(t, tc.dbdes.TenantID.String(), ades.TenantID)
			assert.Equal(t, tc.dbdes.Version, ades.Version)
			assert.Equal(t, tc.dbdes.VersionInfo.Version, ades.VersionInfo.Version)
			assert.Equal(t, tc.dbdes.VersionInfo.Data, ades.VersionInfo.Data)
			assert.Equal(t, tc.dbdes.VersionInfo.HasCredentials, ades.VersionInfo.HasCredentials)
			assert.Equal(t, tc.dbdes.VersionInfo.Created, ades.VersionInfo.Created)
			assert.Equal(t, tc.dbdes.VersionInfo.Observability.GetConfigs()[0].GetPrometheus().Endpoint, ades.VersionInfo.Observability.Configs[0].Prometheus.Endpoint)
			assert.Equal(t, append([]string{}, tc.dbdes.ActiveVersions...), ades.ActiveVersions)
			assert.Equal(t, tc.dbdes.Status, ades.Status)
			assert.Equal(t, tc.dbdes.Created, ades.Created)
			assert.Equal(t, tc.dbdes.Updated, ades.Updated)
			assert.Equal(t, len(tc.dbdesds), len(ades.StatusHistory))
		})
	}
}

func TestAPIDpuExtensionServiceCredentials_ToProto(t *testing.T) {
	t.Run("nil receiver yields nil", func(t *testing.T) {
		var c *APIDpuExtensionServiceCredentials
		assert.Nil(t, c.ToProto())
	})
	t.Run("populates UsernamePassword type", func(t *testing.T) {
		user := "u"
		pass := "p"
		c := &APIDpuExtensionServiceCredentials{RegistryURL: "https://reg/", Username: &user, Password: &pass}
		got := c.ToProto()
		require.NotNil(t, got)
		assert.Equal(t, "https://reg/", got.RegistryUrl)
		up, ok := got.Type.(*corev1.DpuExtensionServiceCredential_UsernamePassword)
		require.True(t, ok)
		require.NotNil(t, up.UsernamePassword)
		assert.Equal(t, "u", up.UsernamePassword.Username)
		assert.Equal(t, "p", up.UsernamePassword.Password)
	})
	t.Run("nil username/password yields no Type", func(t *testing.T) {
		c := &APIDpuExtensionServiceCredentials{RegistryURL: "https://reg/"}
		got := c.ToProto()
		require.NotNil(t, got)
		assert.Equal(t, "https://reg/", got.RegistryUrl)
		assert.Nil(t, got.Type)
	})
}

// TestAPIDpuExtensionServiceCreateRequest_ToProto verifies placement survives the
// REST-to-Core boundary so baseline publication cannot become attachment-based deployment.
// Service VPC requirements must also retain their address family when sent to Core.
func TestAPIDpuExtensionServiceCreateRequest_ToProto(t *testing.T) {
	t.Run("populated request maps fields through", func(t *testing.T) {
		desc := "primary"
		user := "u"
		pass := "p"
		descr := APIDpuExtensionServiceCreateRequest{
			Name:        "svc-a",
			Description: &desc,
			ServiceType: DpuExtensionServiceTypeKubernetesPod,
			SiteID:      uuid.NewString(),
			Data:        "kind: Pod",
			Credentials: &APIDpuExtensionServiceCredentials{
				RegistryURL: "https://reg/",
				Username:    &user,
				Password:    &pass,
			},
		}
		req := descr.ToProto("svc-id-1", "org-1")
		assert.NotNil(t, req)
		assert.Equal(t, "svc-id-1", *req.ServiceId)
		assert.Equal(t, "svc-a", req.ServiceName)
		assert.Equal(t, &desc, req.Description)
		assert.Equal(t, "org-1", req.TenantOrganizationId)
		assert.Equal(t, "kind: Pod", req.Data)
		assert.Equal(t, corev1.DpuExtensionServiceType_KUBERNETES_POD, req.ServiceType)
		assert.NotNil(t, req.Credential)
	})
	t.Run("nil Credentials and Observability yield nil proto fields", func(t *testing.T) {
		// Confirms the nested ToProto calls' nil-receiver behavior is
		// what keeps the request mapper clean.
		descr := APIDpuExtensionServiceCreateRequest{
			Name:        "svc-c",
			ServiceType: DpuExtensionServiceTypeKubernetesPod,
			Data:        "kind: Pod",
		}
		req := descr.ToProto("svc-id-3", "org-1")
		assert.NotNil(t, req)
		assert.Nil(t, req.Credential)
		assert.Nil(t, req.Observability)
	})
	t.Run("DpfHelmChart maps to the DPF service type", func(t *testing.T) {
		// Supply IPv4 requirements with valid Helm placement and chart data to isolate interface conversion.
		descr := APIDpuExtensionServiceCreateRequest{
			ServiceVpcInterfaces: APIServiceVpcInterfaceRequirements{{AddressFamily: cdbm.ServiceVpcAddressFamilyIPv4}}, // Exercise the demand-driven service network.
			Name:                 "svc-d",
			ServiceType:          DpuExtensionServiceTypeDpfHelmChart,
			DpuTarget:            cutil.GetPtr(DpuExtensionServiceDpuTargetAllActive),
			SiteID:               uuid.NewString(),
			Data:                 `{"repoURL":"oci://registry.example.com/charts","chartName":"firewall","chartVersion":"1.2.3","serviceID":"firewall-v1","deployInCluster":false,"security":{"privileged":false,"spiffe":{}}}`,
		}

		// Validate the complete declaration before converting it to the Core request.
		require.NoError(t, descr.Validate())
		req := descr.ToProto("svc-id-5", "org-1")

		// Preserve the Helm definition, interface family, and DPU target in the proto request.
		assert.Equal(t, corev1.DpuExtensionServiceType_DPF_HELM_CHART, req.ServiceType)
		assert.Equal(t, descr.Data, req.Data)
		require.Len(t, req.ServiceVpcInterfaces, 1)
		assert.Equal(t, corev1.ServiceVpcAddressFamily_SERVICE_VPC_ADDRESS_FAMILY_IPV4, req.ServiceVpcInterfaces[0].AddressFamily)
		require.NotNil(t, req.DpuTarget)
		assert.Equal(t, corev1.DpuExtensionServiceDpuTarget_DPU_EXTENSION_SERVICE_DPU_TARGET_ALL_ACTIVE, *req.DpuTarget)
	})
	// Exercise omission and both explicit policies because zero-valued Core enums default to DemandDriven.
	for _, tc := range []struct {
		name   string
		policy *string
		want   corev1.DpuExtensionServiceDeploymentType
	}{
		// Old clients must retain their attachment-based placement when the field is absent.
		{name: "omitted policy", want: corev1.DpuExtensionServiceDeploymentType_DPU_EXTENSION_SERVICE_DEPLOYMENT_TYPE_DEMAND_DRIVEN},
		// Explicit default policy must produce the same Core intent as omission.
		{name: "explicit demand driven", policy: cutil.GetPtr(cdbm.DpuExtensionServiceDeploymentTypeDemandDriven), want: corev1.DpuExtensionServiceDeploymentType_DPU_EXTENSION_SERVICE_DEPLOYMENT_TYPE_DEMAND_DRIVEN},
		// Baseline must cross the wire explicitly and without a host-scoped target.
		{name: "baseline", policy: cutil.GetPtr(cdbm.DpuExtensionServiceDeploymentTypeBaseline), want: corev1.DpuExtensionServiceDeploymentType_DPU_EXTENSION_SERVICE_DEPLOYMENT_TYPE_BASELINE},
	} {
		t.Run(tc.name, func(t *testing.T) {
			// Map a valid Helm request for the selected policy.
			request := APIDpuExtensionServiceCreateRequest{
				Name: "placement-service", ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				DeploymentType: tc.policy, SiteID: uuid.NewString(),
				Data: `{"repoURL":"https://example.com/charts","chartName":"chart","chartVersion":"1.0.0","serviceID":"chart-v1","deployInCluster":false,"security":{"privileged":false}}`,
			}
			if tc.want == corev1.DpuExtensionServiceDeploymentType_DPU_EXTENSION_SERVICE_DEPLOYMENT_TYPE_DEMAND_DRIVEN {
				request.DpuTarget = cutil.GetPtr(DpuExtensionServiceDpuTargetAll)
			}
			require.NoError(t, request.Validate())
			got := request.ToProto("service-id", "tenant-org")

			// Prove the wire policy and target agree with the validated request.
			assert.Equal(t, tc.want, got.DeploymentType)
			assert.Equal(t, request.DpuTarget == nil, got.DpuTarget == nil)
		})
	}

}

// TestAPIDpuExtensionServiceUpdateRequest_ToProto proves omission and explicit removal remain distinct so Core can enforce complete service network updates.
func TestAPIDpuExtensionServiceUpdateRequest_ToProto(t *testing.T) {
	for _, tc := range []struct {
		name        string
		body        string
		wantPresent bool
		wantFamily  corev1.ServiceVpcAddressFamily
	}{
		// The handler fills omitted requirements from the stored service before calling Core.
		{name: "omitted interfaces", body: `{}`},
		// JSON null follows the same omission contract as other optional PATCH fields.
		{name: "null interfaces", body: `{"serviceVpcInterfaces":null}`},
		// An explicit empty list must reach Core as a present wrapper to remove the network.
		{name: "remove interfaces", body: `{"serviceVpcInterfaces":[]}`, wantPresent: true},
		// A populated replacement must retain its address family inside the update wrapper.
		{name: "IPv6 interfaces", body: `{"serviceVpcInterfaces":[{"addressFamily":"IPv6"}]}`, wantPresent: true,
			wantFamily: corev1.ServiceVpcAddressFamily_SERVICE_VPC_ADDRESS_FAMILY_IPV6},
	} {
		t.Run(tc.name, func(t *testing.T) {
			// Decode the HTTP representation so nil versus empty slice presence is exercised.
			var request APIDpuExtensionServiceUpdateRequest
			require.NoError(t, json.Unmarshal([]byte(tc.body), &request))
			require.NoError(t, request.Validate())

			// Convert the complete replacement without supplying omitted requirements.
			got := request.ToProto("service-id")
			require.Equal(t, tc.wantPresent, got.ServiceVpcInterfaces != nil)
			if tc.wantFamily != corev1.ServiceVpcAddressFamily_SERVICE_VPC_ADDRESS_FAMILY_UNSPECIFIED {
				require.Len(t, got.ServiceVpcInterfaces.Interfaces, 1)
				assert.Equal(t, tc.wantFamily, got.ServiceVpcInterfaces.Interfaces[0].AddressFamily)
			} else if tc.wantPresent {
				assert.Empty(t, got.ServiceVpcInterfaces.Interfaces)
			}
		})
	}

	t.Run("populated request maps fields through", func(t *testing.T) {
		name := "svc-b"
		data := "kind: Pod V2"
		desur := APIDpuExtensionServiceUpdateRequest{
			Name: &name,
			Data: &data,
		}
		req := desur.ToProto("svc-id-2")
		assert.NotNil(t, req)
		assert.Equal(t, "svc-id-2", req.ServiceId)
		assert.Equal(t, &name, req.ServiceName)
		assert.Equal(t, "kind: Pod V2", req.Data)
		assert.Nil(t, req.Credential)
		assert.Nil(t, req.Observability)
	})
	t.Run("nil Data leaves proto Data at the zero value", func(t *testing.T) {
		// Update's Data is *string on the request, but a required
		// string on the wire; nil request Data maps to "".
		desur := APIDpuExtensionServiceUpdateRequest{}
		req := desur.ToProto("svc-id-4")
		assert.NotNil(t, req)
		assert.Equal(t, "", req.Data)
		assert.Nil(t, req.Credential)
		assert.Nil(t, req.Observability)
	})
}

// TestNewAPIDpuExtensionServiceSummary verifies nested service summaries expose
// baseline placement so instance-facing responses do not hide deployment policy.
// It also verifies service VPC address families survive conversion, nil requirements become an empty response list, and literal JSON field names remain stable.
func TestNewAPIDpuExtensionServiceSummary(t *testing.T) {
	for _, tc := range []struct {
		name           string
		deploymentType string
		dpuTarget      *string
		interfaces     cdbm.ServiceVpcInterfaceRequirements
		want           APIServiceVpcInterfaceRequirements
		wantJSON       string
	}{
		// Baseline placement has no host target and must expose the absence of a service network.
		{name: "baseline without a service network", deploymentType: cdbm.DpuExtensionServiceDeploymentTypeBaseline,
			want: APIServiceVpcInterfaceRequirements{}, wantJSON: `[]`},
		// Instance-facing summaries must retain the required family of a demand-driven service.
		{name: "demand-driven service network", deploymentType: cdbm.DpuExtensionServiceDeploymentTypeDemandDriven,
			dpuTarget:  cutil.GetPtr(cdbm.DpuExtensionServiceDpuTargetAll),
			interfaces: cdbm.ServiceVpcInterfaceRequirements{{AddressFamily: cdbm.ServiceVpcAddressFamilyIPv6}},
			want:       APIServiceVpcInterfaceRequirements{{AddressFamily: cdbm.ServiceVpcAddressFamilyIPv6}}, wantJSON: `[{"addressFamily":"IPv6"}]`},
	} {
		t.Run(tc.name, func(t *testing.T) {
			// Supply placement and requirements independently so their mappings cannot substitute for each other.
			stored := &cdbm.DpuExtensionService{
				ID: uuid.New(), Name: "service-summary", ServiceType: DpuExtensionServiceTypeDpfHelmChart,
				DeploymentType: tc.deploymentType, DpuTarget: tc.dpuTarget, ServiceVpcInterfaces: tc.interfaces,
			}
			got := NewAPIDpuExtensionServiceSummary(stored)

			// Preserve both the deployment policy and the interface requirements in nested responses.
			assert.Equal(t, tc.deploymentType, got.DeploymentType)
			assert.Equal(t, tc.dpuTarget, got.DpuTarget)
			assert.Equal(t, tc.want, got.ServiceVpcInterfaces)

			// Literal JSON keys catch matching mistakes in response and consumer field tags.
			encoded, err := json.Marshal(got)
			require.NoError(t, err)
			var fields map[string]json.RawMessage
			require.NoError(t, json.Unmarshal(encoded, &fields))
			assert.JSONEq(t, tc.wantJSON, string(fields["serviceVpcInterfaces"]))
		})
	}
}

// TestAPIServiceVpcInterfaceRequirements_Validate verifies unsupported families and extra interfaces fail validation so invalid service network declarations are rejected.
func TestAPIServiceVpcInterfaceRequirements_Validate(t *testing.T) {
	cases := []struct {
		name       string
		interfaces APIServiceVpcInterfaceRequirements
		wantError  bool
	}{
		// IPv4 remains an explicit family rather than the protobuf unspecified default.
		{name: "IPv4", interfaces: APIServiceVpcInterfaceRequirements{{AddressFamily: cdbm.ServiceVpcAddressFamilyIPv4}}},
		// IPv6 has a distinct Core enum and must also be accepted.
		{name: "IPv6", interfaces: APIServiceVpcInterfaceRequirements{{AddressFamily: cdbm.ServiceVpcAddressFamilyIPv6}}},
		// A missing family cannot identify the IP configuration Core must allocate.
		{name: "missing family", interfaces: APIServiceVpcInterfaceRequirements{{}}, wantError: true},
		// Unknown values must fail validation instead of becoming the unspecified enum.
		{name: "unknown family", interfaces: APIServiceVpcInterfaceRequirements{{AddressFamily: "DualStack"}}, wantError: true},
		// Core supports only one service-facing interface per service definition.
		{name: "multiple interfaces", interfaces: APIServiceVpcInterfaceRequirements{
			{AddressFamily: cdbm.ServiceVpcAddressFamilyIPv4}, {AddressFamily: cdbm.ServiceVpcAddressFamilyIPv6},
		}, wantError: true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			// Validate the complete list so element validation and the count limit both run.
			err := tc.interfaces.Validate()

			// Reject only the unsupported declaration selected by this case.
			if tc.wantError {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
			}
		})
	}
}

func TestNewAPIDpuExtensionServiceObservability(t *testing.T) {
	tests := []struct {
		name string
		in   *cdbm.DpuExtensionServiceObservability
	}{
		{name: "nil input returns nil", in: nil},
		{name: "nil inner proto initializes empty configs slice", in: &cdbm.DpuExtensionServiceObservability{}},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			got := NewAPIDpuExtensionServiceObservability(tc.in)
			if tc.in == nil {
				assert.Nil(t, got)
				return
			}
			require.NotNil(t, got)
			assert.Equal(t, []APIDpuExtensionServiceObservabilityConfig{}, got.Configs)
		})
	}
}
