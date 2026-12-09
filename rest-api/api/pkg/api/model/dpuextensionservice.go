// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"encoding/json"
	"errors"
	"fmt"
	"regexp"
	"strings"
	"time"

	validation "github.com/go-ozzo/ozzo-validation/v4"
	validationis "github.com/go-ozzo/ozzo-validation/v4/is"
	k8scorev1 "k8s.io/api/core/v1"
	k8svalidation "k8s.io/apimachinery/pkg/api/validate/content"
	intstr "k8s.io/apimachinery/pkg/util/intstr"
	"sigs.k8s.io/yaml"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model/util"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

const (
	// DpuExtensionServiceTypeKubernetesPod is the service type for Kubernetes Pod
	DpuExtensionServiceTypeKubernetesPod = "KubernetesPod"
	// DpuExtensionServiceTypeDpfHelmChart is the service type for a DPF-managed Helm chart
	DpuExtensionServiceTypeDpfHelmChart = "DpfHelmChart"
	// DpuExtensionServiceDpuTargetPrimary targets the host's primary attached DPU
	DpuExtensionServiceDpuTargetPrimary = "Primary"
	// DpuExtensionServiceDpuTargetAllActive targets DPUs used by the instance network configuration
	DpuExtensionServiceDpuTargetAllActive = "AllActive"
	// DpuExtensionServiceDpuTargetAll targets the host's every attached DPU
	DpuExtensionServiceDpuTargetAll = "All"
	// DpuExtensionServiceMaxDataBytes is the max size of the deployment spec, matching the Core limit
	DpuExtensionServiceMaxDataBytes = 131072
	// DpuExtensionServiceMaxObservabilityConfigs is the max number of observability configs allowed per service version
	DpuExtensionServiceMaxObservabilityConfigs = 20
	// DpuExtensionServiceMaxObservabilityConfigNameLength is the max length for an observability config name
	DpuExtensionServiceMaxObservabilityConfigNameLength = 64
	// DpuExtensionServiceMaxObservabilityPropertyLength is the max length for endpoint and path properties
	DpuExtensionServiceMaxObservabilityPropertyLength = 128
	// DpfCredentialsUnsupportedError reports credentials on a DpfHelmChart request, which Core rejects
	DpfCredentialsUnsupportedError = "`credentials` is unsupported for 'DpfHelmChart' services, they must be preprovisioned in the Site"
	// DpfObservabilityUnsupportedError reports observability on a DpfHelmChart request, which Core rejects
	DpfObservabilityUnsupportedError = "`observability` is unsupported for 'DpfHelmChart' services"
)

var (
	// Allow bracketed IPv6 and dotted hosts; exclude quotes and whitespace from single-quoted YAML targets.
	// Keep in sync with crates/rpc/src/model/extension_service.rs.
	dpuExtensionServiceObservabilityPromEndpointBadRE = regexp.MustCompile(`[^a-zA-Z0-9:\-.\[\]]+`)
	dpuExtensionServiceObservabilityLogPathBadRE      = regexp.MustCompile(`[^a-zA-Z0-9\-_\/\.\@]+`)
)

// ValidatePodYaml checks that the given bytes are a Kubernetes Pod specification
func ValidatePodYaml(yamlData []byte) error {
	var pod k8scorev1.Pod

	if err := yaml.Unmarshal(yamlData, &pod); err != nil {
		return fmt.Errorf("failed to parse yaml: %w", err)
	}

	if pod.Kind != "" && pod.Kind != "Pod" {
		return fmt.Errorf("invalid kind: expected 'Pod', got %q", pod.Kind)
	}

	if len(pod.Spec.Containers) == 0 {
		return errors.New("pod spec must contain at least one container")
	}

	return nil
}

// dpfHelmChartData defines a DPF Helm extension service's Data field
type dpfHelmChartData struct {
	RepoURL          string                        `json:"repoURL"`
	ChartName        string                        `json:"chartName"`
	ChartVersion     string                        `json:"chartVersion"`
	ServiceID        *string                       `json:"serviceID,omitempty"`
	Namespace        *string                       `json:"namespace,omitempty"`
	DeployInCluster  *bool                         `json:"deployInCluster,omitempty"`
	Security         *dpfHelmChartSecurity         `json:"security"`
	Values           map[string]any                `json:"values,omitempty"`
	ServiceDaemonSet *dpfHelmChartServiceDaemonSet `json:"serviceDaemonSet,omitempty"`
}

// dpfHelmChartSecurity defines DPF workload security settings
type dpfHelmChartSecurity struct {
	Privileged *bool                       `json:"privileged"`
	Spiffe     *dpfHelmChartSecuritySpiffe `json:"spiffe,omitempty"`
}

type dpfHelmChartSecuritySpiffe struct{}

// dpfHelmChartServiceDaemonSet defines the supported DaemonSet settings while
// excluding placement fields such as nodeSelector, which NICo owns in Core.
type dpfHelmChartServiceDaemonSet struct {
	Labels         *map[string]string             `json:"labels,omitempty"`
	Annotations    *map[string]string             `json:"annotations,omitempty"`
	Resources      *map[string]intstr.IntOrString `json:"resources,omitempty"`
	UpdateStrategy *dpfDaemonSetUpdateStrategy    `json:"updateStrategy,omitempty"`
}

type dpfDaemonSetUpdateStrategy struct {
	Type          *string                    `json:"type,omitempty"`
	RollingUpdate *dpfDaemonSetRollingUpdate `json:"rollingUpdate,omitempty"`
}

type dpfDaemonSetRollingUpdate struct {
	MaxSurge       *intstr.IntOrString `json:"maxSurge,omitempty"`
	MaxUnavailable *intstr.IntOrString `json:"maxUnavailable,omitempty"`
}

// ValidateDpfHelmChartData checks the REST-facing Helm chart data, including
// the optional namespace, before Core validates and persists the registration.
func ValidateDpfHelmChartData(jsonData []byte) error {
	var chart dpfHelmChartData
	if err := json.Unmarshal(jsonData, &chart); err != nil {
		return fmt.Errorf("failed to parse json: %w", err)
	}

	if chart.RepoURL == "" {
		return errors.New("repoURL must not be empty")
	}

	if !strings.HasPrefix(chart.RepoURL, "oci://") && !strings.HasPrefix(chart.RepoURL, "https://") {
		return errors.New("repoURL must begin with oci:// or https://")
	}

	if chart.ChartName == "" {
		return errors.New("chartName must not be empty")
	}

	if chart.ChartVersion == "" {
		return errors.New("chartVersion must not be empty")
	}

	if chart.ServiceID == nil || *chart.ServiceID == "" {
		return errors.New("serviceID must not be empty")
	}

	if chart.Namespace != nil && len(k8svalidation.IsDNS1123Label(*chart.Namespace)) > 0 {
		return errors.New("namespace must be a DNS label of at most 63 lowercase letters, digits, or hyphens, beginning and ending with a letter or digit")
	}

	if chart.DeployInCluster == nil || *chart.DeployInCluster {
		return errors.New("deployInCluster must be explicitly set to false for DpfHelmChart services")
	}

	if chart.Security == nil || chart.Security.Privileged == nil {
		return errors.New("security.privileged must be specified")
	}

	if serviceDaemonSet, ok := chart.Values["serviceDaemonSet"].(map[string]any); ok {
		if _, reserved := serviceDaemonSet["nodeSelector"]; reserved {
			return errors.New("values may not set NICo-owned field serviceDaemonSet.nodeSelector")
		}
	}

	return nil
}

// APIServiceVpcInterfaceRequirement declares the IP family of a service-facing interface.
type APIServiceVpcInterfaceRequirement struct {
	// AddressFamily is the IPv4 or IPv6 family required by this interface.
	AddressFamily cdbm.ServiceVpcAddressFamily `json:"addressFamily"`
}

// Validate rejects missing and unsupported IP families before requests reach Core.
func (requirement APIServiceVpcInterfaceRequirement) Validate() error {
	return validation.ValidateStruct(&requirement,
		validation.Field(&requirement.AddressFamily, validation.Required,
			validation.In(cdbm.ServiceVpcAddressFamilyIPv4, cdbm.ServiceVpcAddressFamilyIPv6).Error(fmt.Sprintf("must be `IPv4` or `IPv6`, got %q", requirement.AddressFamily))),
	)
}

// APIServiceVpcInterfaceRequirements preserves interface ordinals when replacing a service network.
type APIServiceVpcInterfaceRequirements []APIServiceVpcInterfaceRequirement

// Validate limits service networks to one interface and validates its address family.
func (interfaces APIServiceVpcInterfaceRequirements) Validate() error {
	return validation.Validate([]APIServiceVpcInterfaceRequirement(interfaces), validation.Length(0, 1))
}

// ToDBModel returns the complete interface requirements in attachment ordinal order.
func (interfaces APIServiceVpcInterfaceRequirements) ToDBModel() cdbm.ServiceVpcInterfaceRequirements {
	requirements := make(cdbm.ServiceVpcInterfaceRequirements, 0, len(interfaces))
	for _, requirement := range interfaces {
		requirements = append(requirements, cdbm.ServiceVpcInterfaceRequirement(requirement))
	}
	return requirements
}

// FromDBModel populates an array even for empty requirements so responses preserve the field.
func (interfaces *APIServiceVpcInterfaceRequirements) FromDBModel(requirements cdbm.ServiceVpcInterfaceRequirements) {
	*interfaces = make(APIServiceVpcInterfaceRequirements, 0, len(requirements))
	for _, requirement := range requirements {
		*interfaces = append(*interfaces, APIServiceVpcInterfaceRequirement(requirement))
	}
}

// APIDpuExtensionServiceCreateRequest is the data structure to capture user request to create a new DpuExtensionService
type APIDpuExtensionServiceCreateRequest struct {
	// Name is the name of the DpuExtensionService
	Name string `json:"name"`
	// Description is the description of the DpuExtensionService
	Description *string `json:"description"`
	// ServiceType is the type of service
	ServiceType string `json:"serviceType"`
	// DeploymentType controls deployment at creation or through instance attachment; immutable.
	DeploymentType *string `json:"deploymentType"`
	// DpuTarget selects DPUs for a demand-driven Helm service; absent for baseline and Pod services.
	DpuTarget *string `json:"dpuTarget"`
	// ServiceVpcInterfaces declares service-facing interfaces in attachment ordinal order.
	ServiceVpcInterfaces APIServiceVpcInterfaceRequirements `json:"serviceVpcInterfaces"`
	// SiteID is the ID of the Site
	SiteID string `json:"siteId"`
	// Data is the deployment spec for the DPU Extension Service
	Data string `json:"data"`
	// Credentials are the credentials to download resources
	Credentials *APIDpuExtensionServiceCredentials `json:"credentials"`
	// Observability is the observability configuration for the DPU Extension Service version
	Observability *APIDpuExtensionServiceObservability `json:"observability"`
}

// Validate ensures that the values passed in request are acceptable
func (descr *APIDpuExtensionServiceCreateRequest) Validate() error {
	err := validation.ValidateStruct(descr,
		validation.Field(&descr.Name,
			validation.Required.Error(validationErrorStringLength),
			validation.By(util.ValidateNameCharacters),
			validation.Length(2, 256).Error(validationErrorStringLength)),
		validation.Field(&descr.ServiceType,
			validation.Required.Error(validationErrorValueRequired),
			validation.In(
				DpuExtensionServiceTypeKubernetesPod,
				DpuExtensionServiceTypeDpfHelmChart,
			).Error("must be 'KubernetesPod' or 'DpfHelmChart'")),
		validation.Field(&descr.DeploymentType,
			validation.When(descr.DeploymentType != nil, validation.Required),
			validation.In(cdbm.DpuExtensionServiceDeploymentTypeDemandDriven, cdbm.DpuExtensionServiceDeploymentTypeBaseline).Error("must be `DemandDriven` or `Baseline`")),
		validation.Field(&descr.ServiceVpcInterfaces,
			validation.Empty.When(len(descr.ServiceVpcInterfaces) > 0 &&
				(descr.ServiceType != DpuExtensionServiceTypeDpfHelmChart ||
					(descr.DeploymentType != nil && *descr.DeploymentType == cdbm.DpuExtensionServiceDeploymentTypeBaseline))).Error("supported only for `DemandDriven` `DpfHelmChart` services")),
		validation.Field(&descr.SiteID,
			validation.Required.Error(validationErrorValueRequired),
			validationis.UUID.Error(validationErrorInvalidUUID)),
		validation.Field(&descr.Data,
			validation.Required.Error(validationErrorValueRequired),
			validation.Length(0, DpuExtensionServiceMaxDataBytes).Error(fmt.Sprintf("must not exceed %d bytes", DpuExtensionServiceMaxDataBytes))),
	)
	if err != nil {
		return err
	}

	if descr.DeploymentType != nil && *descr.DeploymentType == cdbm.DpuExtensionServiceDeploymentTypeBaseline {
		if descr.ServiceType != DpuExtensionServiceTypeDpfHelmChart {
			return validation.Errors{"deploymentType": errors.New("`Baseline` is supported only for `DpfHelmChart` services")}
		}
		if descr.DpuTarget != nil {
			return validation.Errors{"dpuTarget": errors.New("cannot be specified for `Baseline` services")}
		}
	} else if descr.ServiceType == DpuExtensionServiceTypeDpfHelmChart {
		if descr.DpuTarget == nil {
			return validation.Errors{
				"dpuTarget": errors.New("must be specified for `DpfHelmChart` services"),
			}
		}
		if err = validation.Validate(
			*descr.DpuTarget,
			validation.Required.Error("must be specified for `DpfHelmChart` services"),
			validation.In(
				DpuExtensionServiceDpuTargetPrimary,
				DpuExtensionServiceDpuTargetAllActive,
				DpuExtensionServiceDpuTargetAll,
			).Error("must be one of `Primary`, `AllActive`, or `All`"),
		); err != nil {
			return validation.Errors{
				"dpuTarget": err,
			}
		}
	} else if descr.DpuTarget != nil {
		return validation.Errors{
			"dpuTarget": errors.New("cannot be specified for `KubernetesPod` services"),
		}
	}

	switch descr.ServiceType {
	case DpuExtensionServiceTypeKubernetesPod:
		err = ValidatePodYaml([]byte(descr.Data))
	case DpuExtensionServiceTypeDpfHelmChart:
		err = ValidateDpfHelmChartData([]byte(descr.Data))
	}
	if err != nil {
		return err
	}

	// Validate credentials if provided
	if descr.Credentials != nil {
		if descr.ServiceType == DpuExtensionServiceTypeDpfHelmChart {
			return errors.New(DpfCredentialsUnsupportedError)
		}
		err = descr.Credentials.Validate()
		if err != nil {
			return err
		}
	}

	if descr.Observability != nil {
		if descr.ServiceType == DpuExtensionServiceTypeDpfHelmChart {
			return errors.New(DpfObservabilityUnsupportedError)
		}
		err = descr.Observability.Validate()
		if err != nil {
			return err
		}
	}

	return nil
}

// APIDpuExtensionServiceUpdateRequest is the data structure to capture user request to update a DpuExtensionService
type APIDpuExtensionServiceUpdateRequest struct {
	// Name is the name of the DpuExtensionService
	Name *string `json:"name"`
	// Description is the description of the DpuExtensionService
	Description *string `json:"description"`
	// ServiceVpcInterfaces replaces the complete list; an empty list removes the service network.
	// Omission or null preserves the stored requirements.
	ServiceVpcInterfaces APIServiceVpcInterfaceRequirements `json:"serviceVpcInterfaces"`
	// Data is the deployment spec for the DPU Extension Service
	Data *string `json:"data"`
	// Credentials are the credentials to download resources
	Credentials *APIDpuExtensionServiceCredentials `json:"credentials"`
	// Observability is the observability configuration for the DPU Extension Service version
	Observability *APIDpuExtensionServiceObservability `json:"observability"`
}

// Validate ensures that the values passed in request are acceptable
func (desur *APIDpuExtensionServiceUpdateRequest) Validate() error {
	err := validation.ValidateStruct(desur,
		validation.Field(&desur.Name,
			validation.When(desur.Name != nil, validation.Required.Error(validationErrorStringLength)),
			validation.When(desur.Name != nil, validation.By(util.ValidateNameCharacters)),
			validation.When(desur.Name != nil, validation.Length(2, 256).Error(validationErrorStringLength))),
		validation.Field(&desur.ServiceVpcInterfaces),
		validation.Field(&desur.Data,
			validation.When(desur.Data != nil, validation.Length(0, DpuExtensionServiceMaxDataBytes).Error(fmt.Sprintf("must not exceed %d bytes", DpuExtensionServiceMaxDataBytes)))),
	)
	if err != nil {
		return err
	}

	// Validate credentials if provided
	if desur.Credentials != nil {
		err = desur.Credentials.Validate()
		if err != nil {
			return err
		}
	}

	if desur.Observability != nil {
		err = desur.Observability.Validate()
		if err != nil {
			return err
		}
	}

	return nil
}

// APIDpuExtensionServiceCredentials is the data structure for registry credentials
type APIDpuExtensionServiceCredentials struct {
	// RegistryURL is the URL for the registry
	RegistryURL string `json:"registryUrl"`
	// Username for the registry
	Username *string `json:"username"`
	// Password for the registry
	Password *string `json:"password"`
}

// Validate ensures that the credentials are valid
func (desc APIDpuExtensionServiceCredentials) Validate() error {
	return validation.ValidateStruct(&desc,
		validation.Field(&desc.RegistryURL,
			validation.Required.Error(validationErrorValueRequired),
			validationis.URL.Error("must be a valid URL")),
		validation.Field(&desc.Username,
			validation.When(desc.RegistryURL != "", validation.Required.Error("`username` must be specified if `registryUrl` is specified"))),
		validation.Field(&desc.Password,
			validation.When(desc.RegistryURL != "", validation.Required.Error("`password` must be specified if `registryUrl` is specified"))),
	)
}

// ToProto converts the API credentials into the workflow proto
// representation. Returns nil for a nil receiver. Validation should
// have already established that Username and Password are non-nil
// when RegistryURL is non-empty; the nil guards below are defensive
// so a misuse panics with a clear shape failure rather than an opaque
// nil-deref.
func (desc *APIDpuExtensionServiceCredentials) ToProto() *corev1.DpuExtensionServiceCredential {
	if desc == nil {
		return nil
	}
	cred := &corev1.DpuExtensionServiceCredential{
		RegistryUrl: desc.RegistryURL,
	}
	if desc.Username != nil && desc.Password != nil {
		cred.Type = &corev1.DpuExtensionServiceCredential_UsernamePassword{
			UsernamePassword: &corev1.UsernamePassword{
				Username: *desc.Username,
				Password: *desc.Password,
			},
		}
	}
	return cred
}

// ToProto converts a validated APIDpuExtensionServiceCreateRequest into
// the workflow proto request. serviceID is the DB-generated ID for the
// new service and tenantOrg is the owning tenant's organization ID;
// neither is on the request body.
//
// The method trusts that the request has already been Validated. The
// nested `Credentials.ToProto()` and `Observability.ToProto()` calls
// each handle a nil receiver, so no outer guard is needed here.
func (descr *APIDpuExtensionServiceCreateRequest) ToProto(serviceID, tenantOrg string) *corev1.CreateDpuExtensionServiceRequest {
	req := &corev1.CreateDpuExtensionServiceRequest{
		ServiceId:            &serviceID,
		ServiceName:          descr.Name,
		Description:          descr.Description,
		TenantOrganizationId: tenantOrg,
		Data:                 descr.Data,
		Credential:           descr.Credentials.ToProto(),
		Observability:        descr.Observability.ToProto(),
		ServiceVpcInterfaces: descr.ServiceVpcInterfaces.ToDBModel().ToProto(),
	}
	if descr.DeploymentType != nil && *descr.DeploymentType == cdbm.DpuExtensionServiceDeploymentTypeBaseline {
		req.DeploymentType = corev1.DpuExtensionServiceDeploymentType_DPU_EXTENSION_SERVICE_DEPLOYMENT_TYPE_BASELINE
	}
	if descr.ServiceType == DpuExtensionServiceTypeKubernetesPod {
		req.ServiceType = corev1.DpuExtensionServiceType_KUBERNETES_POD
	} else {
		req.ServiceType = corev1.DpuExtensionServiceType_DPF_HELM_CHART
		if descr.DpuTarget != nil {
			target := map[string]corev1.DpuExtensionServiceDpuTarget{
				DpuExtensionServiceDpuTargetPrimary:   corev1.DpuExtensionServiceDpuTarget_DPU_EXTENSION_SERVICE_DPU_TARGET_PRIMARY,
				DpuExtensionServiceDpuTargetAllActive: corev1.DpuExtensionServiceDpuTarget_DPU_EXTENSION_SERVICE_DPU_TARGET_ALL_ACTIVE,
				DpuExtensionServiceDpuTargetAll:       corev1.DpuExtensionServiceDpuTarget_DPU_EXTENSION_SERVICE_DPU_TARGET_ALL,
			}[*descr.DpuTarget]
			req.DpuTarget = &target
		}
	}
	return req
}

// ToProto converts a validated APIDpuExtensionServiceUpdateRequest into
// the workflow proto request. serviceID identifies the service being
// updated.
//
// The method trusts that the request has already been Validated. The
// nested `Credentials.ToProto()` and `Observability.ToProto()` calls
// each handle a nil receiver, so no outer guard is needed here.
func (desur *APIDpuExtensionServiceUpdateRequest) ToProto(serviceID string) *corev1.UpdateDpuExtensionServiceRequest {
	req := &corev1.UpdateDpuExtensionServiceRequest{
		ServiceId:     serviceID,
		ServiceName:   desur.Name,
		Description:   desur.Description,
		Credential:    desur.Credentials.ToProto(),
		Observability: desur.Observability.ToProto(),
	}
	// Leave omitted requirements for the handler to fill from the stored service.
	if desur.ServiceVpcInterfaces != nil {
		req.ServiceVpcInterfaces = &corev1.ServiceVpcInterfaceRequirements{
			Interfaces: desur.ServiceVpcInterfaces.ToDBModel().ToProto(),
		}
	}
	if desur.Data != nil {
		req.Data = *desur.Data
	}
	return req
}

// APIDpuExtensionService is the data structure to capture API representation of a DpuExtensionService
type APIDpuExtensionService struct {
	// ID is the unique UUID v4 identifier for the DpuExtensionService
	ID string `json:"id"`
	// Name is the name of the DpuExtensionService
	Name string `json:"name"`
	// Description is the description of the DpuExtensionService
	Description *string `json:"description"`
	// ServiceType is the type of service
	ServiceType string `json:"serviceType"`
	// DeploymentType controls deployment at creation or through instance attachment; immutable.
	DeploymentType string `json:"deploymentType"`
	// DpuTarget selects DPUs for a demand-driven Helm service; absent for baseline and Pod services.
	DpuTarget *string `json:"dpuTarget"`
	// ServiceVpcInterfaces declares service-facing interfaces in attachment ordinal order.
	ServiceVpcInterfaces APIServiceVpcInterfaceRequirements `json:"serviceVpcInterfaces"`
	// SiteID is the ID of the Site
	SiteID string `json:"siteId"`
	// Site is the summary of the site
	Site *APISiteSummary `json:"site,omitempty"`
	// TenantID is the ID of the Tenant
	TenantID string `json:"tenantId"`
	// Tenant is the summary of the tenant
	Tenant *APITenantSummary `json:"tenant,omitempty"`
	// Version is the latest version of the DPU Extension Service
	Version *string `json:"version"`
	// VersionInfo holds the details for the latest version
	VersionInfo *APIDpuExtensionServiceVersionInfo `json:"versionInfo"`
	// ActiveVersions is a list of active versions available for deployment
	ActiveVersions []string `json:"activeVersions"`
	// Status is the status of the DpuExtensionService
	Status string `json:"status"`
	// StatusHistory is the status detail records for the DpuExtensionService over time
	StatusHistory []APIStatusDetail `json:"statusHistory"`
	// Created indicates the ISO datetime string for when the DpuExtensionService was created
	Created time.Time `json:"created"`
	// Updated indicates the ISO datetime string for when the DpuExtensionService was last updated
	Updated time.Time `json:"updated"`
}

// NewAPIDpuExtensionService creates and returns a new APIDpuExtensionService object
func NewAPIDpuExtensionService(dbdes *cdbm.DpuExtensionService, dbdesds []cdbm.StatusDetail) *APIDpuExtensionService {
	apiDpuExtensionService := &APIDpuExtensionService{
		ID:             dbdes.ID.String(),
		Name:           dbdes.Name,
		Description:    dbdes.Description,
		ServiceType:    dbdes.ServiceType,
		DeploymentType: dbdes.DeploymentType,
		DpuTarget:      dbdes.DpuTarget,
		SiteID:         dbdes.SiteID.String(),
		TenantID:       dbdes.TenantID.String(),
		Version:        dbdes.Version,
		ActiveVersions: append([]string{}, dbdes.ActiveVersions...),
		Status:         dbdes.Status,
		StatusHistory:  []APIStatusDetail{},
		Created:        dbdes.Created,
		Updated:        dbdes.Updated,
	}

	apiDpuExtensionService.ServiceVpcInterfaces.FromDBModel(dbdes.ServiceVpcInterfaces)

	if dbdes.VersionInfo != nil {
		apiDpuExtensionService.VersionInfo = NewAPIDpuExtensionServiceVersionInfo(dbdes.VersionInfo)
	}

	if dbdes.Site != nil {
		apiDpuExtensionService.Site = NewAPISiteSummary(dbdes.Site)
	}

	if dbdes.Tenant != nil {
		apiDpuExtensionService.Tenant = NewAPITenantSummary(dbdes.Tenant)
	}

	apiDpuExtensionService.StatusHistory = []APIStatusDetail{}
	for _, dbsd := range dbdesds {
		apiDpuExtensionService.StatusHistory = append(apiDpuExtensionService.StatusHistory, NewAPIStatusDetail(dbsd))
	}

	return apiDpuExtensionService
}

// APIDpuExtensionServiceSummary is the data structure to capture API summary of a DpuExtensionService
type APIDpuExtensionServiceSummary struct {
	// ID is the unique UUID v4 identifier for the DpuExtensionService
	ID string `json:"id"`
	// Name is the name of the DpuExtensionService
	Name string `json:"name"`
	// ServiceType is the type of service
	ServiceType string `json:"serviceType"`
	// DeploymentType controls deployment at creation or through instance attachment; immutable.
	DeploymentType string `json:"deploymentType"`
	// DpuTarget selects DPUs for a demand-driven Helm service; absent for baseline and Pod services.
	DpuTarget *string `json:"dpuTarget"`
	// ServiceVpcInterfaces declares service-facing interfaces in attachment ordinal order.
	ServiceVpcInterfaces APIServiceVpcInterfaceRequirements `json:"serviceVpcInterfaces"`
	// LatestVersion is the latest version of the DPU Extension Service
	LatestVersion *string `json:"latestVersion"`
	// Status is the status of the DpuExtensionService
	Status string `json:"status"`
}

// NewAPIDpuExtensionServiceSummary creates and returns a new APIDpuExtensionServiceSummary object
func NewAPIDpuExtensionServiceSummary(dbdes *cdbm.DpuExtensionService) *APIDpuExtensionServiceSummary {
	var serviceVpcInterfaces APIServiceVpcInterfaceRequirements
	serviceVpcInterfaces.FromDBModel(dbdes.ServiceVpcInterfaces)
	return &APIDpuExtensionServiceSummary{
		ID:                   dbdes.ID.String(),
		Name:                 dbdes.Name,
		ServiceType:          dbdes.ServiceType,
		DeploymentType:       dbdes.DeploymentType,
		DpuTarget:            dbdes.DpuTarget,
		ServiceVpcInterfaces: serviceVpcInterfaces,
		LatestVersion:        dbdes.Version,
		Status:               dbdes.Status,
	}
}

// APIDpuExtensionServiceVersionInfo is the data structure for version information
type APIDpuExtensionServiceVersionInfo struct {
	// Version is the version identifier
	Version string `json:"version"`
	// Data is the deployment spec
	Data string `json:"data"`
	// HasCredentials indicates if this version has credentials
	HasCredentials bool `json:"hasCredentials"`
	// Created indicates when this version was created
	Created time.Time `json:"created"`
	// Observability is the observability configuration for this version
	Observability *APIDpuExtensionServiceObservability `json:"observability"`
}

// NewAPIDpuExtensionServiceVersionInfo creates and returns a new APIDpuExtensionServiceVersionInfo object
func NewAPIDpuExtensionServiceVersionInfo(dbv *cdbm.DpuExtensionServiceVersionInfo) *APIDpuExtensionServiceVersionInfo {
	return &APIDpuExtensionServiceVersionInfo{
		Version:        dbv.Version,
		Data:           dbv.Data,
		HasCredentials: dbv.HasCredentials,
		Created:        dbv.Created,
		Observability:  NewAPIDpuExtensionServiceObservability(dbv.Observability),
	}
}

// APIDpuExtensionServiceObservability is the data structure for DPU Extension Service observability
type APIDpuExtensionServiceObservability struct {
	// Configs are the observability configurations for the service version
	Configs []APIDpuExtensionServiceObservabilityConfig `json:"configs"`
}

// Validate ensures that the observability configuration is valid
func (deso APIDpuExtensionServiceObservability) Validate() error {
	err := validation.ValidateStruct(&deso,
		validation.Field(&deso.Configs,
			validation.By(func(value any) error {
				configs, ok := value.([]APIDpuExtensionServiceObservabilityConfig)
				if !ok {
					return fmt.Errorf("must be a valid list of observability configs")
				}
				if len(configs) > DpuExtensionServiceMaxObservabilityConfigs {
					return fmt.Errorf("must not contain more than %d observability configs", DpuExtensionServiceMaxObservabilityConfigs)
				}
				return nil
			})),
	)
	if err != nil {
		return err
	}

	for idx, cfg := range deso.Configs {
		if err = cfg.Validate(); err != nil {
			return fmt.Errorf("configs[%d]: %w", idx, err)
		}
	}

	return nil
}

// APIDpuExtensionServiceObservabilityConfig is the data structure for a single DPU Extension Service observability config
type APIDpuExtensionServiceObservabilityConfig struct {
	// Name is the name of the service or service component being monitored
	Name *string `json:"name"`
	// Prometheus holds prometheus scrape configuration
	Prometheus *APIDpuExtensionServiceObservabilityConfigPrometheus `json:"prometheus,omitempty"`
	// Logging holds logging configuration
	Logging *APIDpuExtensionServiceObservabilityConfigLogging `json:"logging,omitempty"`
}

// Validate ensures that the observability config is valid
func (desoc APIDpuExtensionServiceObservabilityConfig) Validate() error {
	if desoc.Name != nil {
		if strings.TrimSpace(*desoc.Name) == "" {
			return fmt.Errorf("name must be non-empty")
		}
		if len(*desoc.Name) > DpuExtensionServiceMaxObservabilityConfigNameLength {
			return fmt.Errorf("name length must not exceed %d", DpuExtensionServiceMaxObservabilityConfigNameLength)
		}
	}

	configCount := 0
	if desoc.Prometheus != nil {
		configCount++
	}
	if desoc.Logging != nil {
		configCount++
	}
	if configCount != 1 {
		return fmt.Errorf("exactly one of `prometheus` or `logging` must be specified")
	}

	switch {
	case desoc.Prometheus != nil:
		if err := desoc.Prometheus.Validate(); err != nil {
			return err
		}
	case desoc.Logging != nil:
		if err := desoc.Logging.Validate(); err != nil {
			return err
		}
	}

	return nil
}

// APIDpuExtensionServiceObservabilityConfigPrometheus is the data structure for prometheus observability config
type APIDpuExtensionServiceObservabilityConfigPrometheus struct {
	// ScrapeIntervalSeconds is how often prometheus should scrape the endpoint
	ScrapeIntervalSeconds uint32 `json:"scrapeIntervalSeconds"`
	// Endpoint is the prometheus scrape endpoint
	Endpoint string `json:"endpoint"`
}

// Validate ensures that the prometheus observability config is valid
func (desop APIDpuExtensionServiceObservabilityConfigPrometheus) Validate() error {
	err := validation.ValidateStruct(&desop,
		validation.Field(&desop.ScrapeIntervalSeconds,
			validation.Required.Error("must be greater than 0"),
			validation.Min(uint32(1)).Error("must be greater than 0")),
		validation.Field(&desop.Endpoint, validation.Required.Error(validationErrorValueRequired)),
		validation.Field(&desop.Endpoint, validation.Length(0, DpuExtensionServiceMaxObservabilityPropertyLength).Error(fmt.Sprintf("length must not exceed %d", DpuExtensionServiceMaxObservabilityPropertyLength))),
	)
	if err != nil {
		return err
	}

	if dpuExtensionServiceObservabilityPromEndpointBadRE.MatchString(desop.Endpoint) {
		return fmt.Errorf("endpoint contains invalid characters")
	}

	return nil
}

// APIDpuExtensionServiceObservabilityConfigLogging is the data structure for logging observability config
type APIDpuExtensionServiceObservabilityConfigLogging struct {
	// Path is the log path to collect
	Path string `json:"path"`
}

// Validate ensures that the logging observability config is valid
func (desol APIDpuExtensionServiceObservabilityConfigLogging) Validate() error {
	err := validation.ValidateStruct(&desol,
		validation.Field(&desol.Path, validation.Required.Error(validationErrorValueRequired)),
		validation.Field(&desol.Path, validation.Length(0, DpuExtensionServiceMaxObservabilityPropertyLength).Error(fmt.Sprintf("length must not exceed %d", DpuExtensionServiceMaxObservabilityPropertyLength))),
	)
	if err != nil {
		return err
	}

	if dpuExtensionServiceObservabilityLogPathBadRE.MatchString(desol.Path) {
		return fmt.Errorf("path contains invalid characters")
	}

	return nil
}

// ToProto converts the Prometheus sub-config to its protobuf
// representation. Trusts that `Validate` has already been run.
func (desop *APIDpuExtensionServiceObservabilityConfigPrometheus) ToProto() *corev1.DpuExtensionServiceObservabilityConfigPrometheus {
	if desop == nil {
		return nil
	}
	return &corev1.DpuExtensionServiceObservabilityConfigPrometheus{
		ScrapeIntervalSeconds: desop.ScrapeIntervalSeconds,
		Endpoint:              desop.Endpoint,
	}
}

// ToProto converts the Logging sub-config to its protobuf
// representation. Trusts that `Validate` has already been run.
func (desol *APIDpuExtensionServiceObservabilityConfigLogging) ToProto() *corev1.DpuExtensionServiceObservabilityConfigLogging {
	if desol == nil {
		return nil
	}
	return &corev1.DpuExtensionServiceObservabilityConfigLogging{
		Path: desol.Path,
	}
}

// ToProto converts a single observability config (Name plus exactly one
// of Prometheus / Logging) to its protobuf representation. The two
// sub-configs are modeled as a proto oneof; `Validate` enforces that
// exactly one is set.
func (desoc *APIDpuExtensionServiceObservabilityConfig) ToProto() *corev1.DpuExtensionServiceObservabilityConfig {
	if desoc == nil {
		return nil
	}
	proto := &corev1.DpuExtensionServiceObservabilityConfig{
		Name: desoc.Name,
	}
	switch {
	case desoc.Prometheus != nil:
		proto.Config = &corev1.DpuExtensionServiceObservabilityConfig_Prometheus{
			Prometheus: desoc.Prometheus.ToProto(),
		}
	case desoc.Logging != nil:
		proto.Config = &corev1.DpuExtensionServiceObservabilityConfig_Logging{
			Logging: desoc.Logging.ToProto(),
		}
	}
	return proto
}

// ToProto converts an API observability definition to the protobuf
// representation passed to NICo. Delegates per-config conversion to
// `APIDpuExtensionServiceObservabilityConfig.ToProto`.
func (apiObservability *APIDpuExtensionServiceObservability) ToProto() *corev1.DpuExtensionServiceObservability {
	if apiObservability == nil {
		return nil
	}
	protoObservability := &corev1.DpuExtensionServiceObservability{
		Configs: make([]*corev1.DpuExtensionServiceObservabilityConfig, 0, len(apiObservability.Configs)),
	}
	for _, cfg := range apiObservability.Configs {
		protoObservability.Configs = append(protoObservability.Configs, cfg.ToProto())
	}
	return protoObservability
}

// FromProto populates API version info from the site-agent protobuf form.
func (apiVersionInfo *APIDpuExtensionServiceVersionInfo) FromProto(protoVersionInfo *corev1.DpuExtensionServiceVersionInfo, fallbackTime time.Time) {
	if apiVersionInfo == nil || protoVersionInfo == nil {
		return
	}

	dbVersionInfo := &cdbm.DpuExtensionServiceVersionInfo{}
	dbVersionInfo.FromProto(protoVersionInfo, fallbackTime)

	*apiVersionInfo = APIDpuExtensionServiceVersionInfo{
		Version:        dbVersionInfo.Version,
		Data:           dbVersionInfo.Data,
		HasCredentials: dbVersionInfo.HasCredentials,
		Created:        dbVersionInfo.Created,
		Observability:  NewAPIDpuExtensionServiceObservability(dbVersionInfo.Observability),
	}
}

// FromProto populates API observability from the site-agent protobuf form.
func (apiObservability *APIDpuExtensionServiceObservability) FromProto(protoObservability *corev1.DpuExtensionServiceObservability) {
	if apiObservability == nil || protoObservability == nil {
		return
	}

	apiObservability.Configs = make([]APIDpuExtensionServiceObservabilityConfig, 0, len(protoObservability.Configs))

	for _, cfg := range protoObservability.Configs {
		if cfg == nil {
			continue
		}

		apiCfg := APIDpuExtensionServiceObservabilityConfig{
			Name: cfg.Name,
		}

		// A single observability config is modeled as a proto oneof,
		// so exactly one of these options should be populated.
		if cfg.GetPrometheus() != nil {
			apiCfg.Prometheus = &APIDpuExtensionServiceObservabilityConfigPrometheus{
				ScrapeIntervalSeconds: cfg.GetPrometheus().ScrapeIntervalSeconds,
				Endpoint:              cfg.GetPrometheus().Endpoint,
			}
		}

		if cfg.GetLogging() != nil {
			apiCfg.Logging = &APIDpuExtensionServiceObservabilityConfigLogging{
				Path: cfg.GetLogging().Path,
			}
		}

		apiObservability.Configs = append(apiObservability.Configs, apiCfg)
	}
}

// NewAPIDpuExtensionServiceObservability creates and returns a new APIDpuExtensionServiceObservability object
func NewAPIDpuExtensionServiceObservability(dbo *cdbm.DpuExtensionServiceObservability) *APIDpuExtensionServiceObservability {
	if dbo == nil {
		return nil
	}

	apiObservability := &APIDpuExtensionServiceObservability{
		Configs: []APIDpuExtensionServiceObservabilityConfig{},
	}
	apiObservability.FromProto(dbo.DpuExtensionServiceObservability)
	return apiObservability
}
