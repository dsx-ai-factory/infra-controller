// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"time"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model/util"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	validation "github.com/go-ozzo/ozzo-validation/v4"
	validationis "github.com/go-ozzo/ozzo-validation/v4/is"
)

var (
	ErrMsgNotConfigurableByProvider = "value is not configurable by Provider"
	ErrMsgNotConfigurableByTenant   = "value is not configurable by Tenant"

	MachineStatsAllocatedInUse    = "allocatedInUse"
	MachineStatsAllocatedNotInUse = "allocatedNotInUse"
	MachineStatsUnallocated       = "unallocated"
)

// APISiteCreateRequest captures the request data for creating a new site
type APISiteCreateRequest struct {
	// Name is the name of the site
	Name string `json:"name"`
	// Description is the description of the site
	Description *string `json:"description"`
	// SerialConsoleHostname is the serial console hostname of the site
	SerialConsoleHostname *string `json:"serialConsoleHostname"`
	// Location identifies site location
	Location *APISiteLocation `json:"location"`
	// Contact identifies site contact
	Contact *APISiteContact `json:"contact"`
}

// Validate validates Site create request data
func (ascr APISiteCreateRequest) Validate() error {
	err := validation.ValidateStruct(&ascr,
		validation.Field(&ascr.Name,
			validation.Required.Error(validationErrorStringLength),
			validation.By(util.ValidateNameCharacters),
			validation.Length(2, 256).Error(validationErrorStringLength)),
		validation.Field(&ascr.SerialConsoleHostname, validationis.Host.Error(validationErrorInvalidHostname)),
	)

	if err != nil {
		return err
	}

	return nil
}

type APISiteCapabilitiesUpdateRequest struct {
	TenantSitePrefix          *bool `json:"tenantSitePrefix"`
	NativeNetworking          *bool `json:"nativeNetworking"`
	NetworkSecurityGroup      *bool `json:"networkSecurityGroup"`
	ImageBasedOperatingSystem *bool `json:"imageBasedOperatingSystem"`
	DPSPowerManagement        *bool `json:"dpsPowerManagement"`
	// Flow, VpcSlaac, and NVLinkPartition are accepted by the binder so update attempts can be
	// rejected explicitly. Site config inventory is the only writer for these fields.
	Flow            *bool `json:"flow"`
	VpcSlaac        *bool `json:"vpcSlaac"`
	NVLinkPartition *bool `json:"nvLinkPartition"`
}

func (ascur APISiteCapabilitiesUpdateRequest) ToSiteConfig(existing *cdbm.SiteConfig) *cdbm.SiteConfig {
	cfg := existing
	if cfg == nil {
		cfg = &cdbm.SiteConfig{}
	}

	if ascur.TenantSitePrefix != nil {
		cfg.TenantSitePrefix = *ascur.TenantSitePrefix
	}

	if ascur.NativeNetworking != nil {
		cfg.NativeNetworking = *ascur.NativeNetworking
	}

	if ascur.NetworkSecurityGroup != nil {
		cfg.NetworkSecurityGroup = *ascur.NetworkSecurityGroup
	}

	if ascur.ImageBasedOperatingSystem != nil {
		cfg.ImageBasedOperatingSystem = *ascur.ImageBasedOperatingSystem
	}

	if ascur.DPSPowerManagement != nil {
		cfg.DPSPowerManagement = *ascur.DPSPowerManagement
	}

	return cfg
}

// APISiteUpdateRequest captures the request data for updating a new site
type APISiteUpdateRequest struct {
	// Name is the name of the site
	Name *string `json:"name"`
	// Description is the description of the site
	Description *string `json:"description"`
	// RenewRegistrationToken is a flag to renew the registration token
	RenewRegistrationToken *bool `json:"renewRegistrationToken"`
	// SerialConsoleHostname is the serial console hostname of the site
	SerialConsoleHostname *string `json:"serialConsoleHostname"`
	// IsSerialConsoleEnabled is a flag to indicate if serial console is enabled
	IsSerialConsoleEnabled *bool `json:"isSerialConsoleEnabled"`
	// SerialConsoleIdleTimeout is the idle timeout for a serial console session
	SerialConsoleIdleTimeout *int `json:"serialConsoleIdleTimeout"`
	// SerialConsoleMaxSessionLength is the maximum session length for a serial console session
	SerialConsoleMaxSessionLength *int `json:"serialConsoleMaxSessionLength"`
	// IsSerialConsoleSSHKeysEnabled indicates if Tenant has enabled/disabled serial console access
	IsSerialConsoleSSHKeysEnabled *bool `json:"isSerialConsoleSSHKeysEnabled"`
	// Location updates location of the site
	Location *APISiteLocation `json:"location"`
	// Contact updates contact for the site
	Contact *APISiteContact `json:"contact"`
	// Capabilities updates capabilities for the site
	Capabilities *APISiteCapabilitiesUpdateRequest `json:"capabilities"`
}

// Validate validates Site update request data
func (asur APISiteUpdateRequest) Validate(isProvider bool, isTenant bool) error {
	var err error

	if isProvider {
		// Validate fields that can only be set by Provider
		err = validation.ValidateStruct(&asur,
			validation.Field(&asur.Name,
				validation.NilOrNotEmpty.Error(validationErrorStringLength),
				validation.When(asur.Name != nil, validation.By(util.ValidateNameCharacters)),
				validation.When(asur.Name != nil, validation.Length(2, 256).Error(validationErrorStringLength))),
			validation.Field(&asur.SerialConsoleHostname, validationis.Host.Error(validationErrorInvalidHostname)),
			validation.Field(&asur.SerialConsoleIdleTimeout, validation.Min(1).Error("value must be greater than 0")),
			validation.Field(&asur.SerialConsoleMaxSessionLength, validation.Min(1).Error("value must be greater than 0")),
		)
		if err == nil && asur.Capabilities != nil {
			err = validation.ValidateStruct(asur.Capabilities,
				validation.Field(&asur.Capabilities.Flow, validation.Nil.Error(ErrMsgNotConfigurableByProvider)),
				validation.Field(&asur.Capabilities.VpcSlaac, validation.Nil.Error(ErrMsgNotConfigurableByProvider)),
				validation.Field(&asur.Capabilities.NVLinkPartition, validation.Nil.Error(ErrMsgNotConfigurableByProvider)),
			)
		}
	} else {
		// Request is not from a user with Provider role, reject updates to fields that can only be set by Provider
		err = validation.ValidateStruct(&asur,
			validation.Field(&asur.Name, validation.Nil.Error(ErrMsgNotConfigurableByTenant)),
			validation.Field(&asur.Description, validation.Nil.Error(ErrMsgNotConfigurableByTenant)),
			validation.Field(&asur.RenewRegistrationToken, validation.Nil.Error(ErrMsgNotConfigurableByTenant)),
			validation.Field(&asur.IsSerialConsoleEnabled, validation.Nil.Error(ErrMsgNotConfigurableByTenant)),
			validation.Field(&asur.SerialConsoleHostname, validation.Nil.Error(ErrMsgNotConfigurableByTenant)),
			validation.Field(&asur.SerialConsoleIdleTimeout, validation.Nil.Error(ErrMsgNotConfigurableByTenant)),
			validation.Field(&asur.SerialConsoleMaxSessionLength, validation.Nil.Error(ErrMsgNotConfigurableByTenant)),
			validation.Field(&asur.Capabilities, validation.Nil.Error(ErrMsgNotConfigurableByTenant)),
		)
	}

	if err != nil {
		return err
	}

	if isTenant {
		// Validate fields that can only be set by Tenant
		err = validation.ValidateStruct(&asur,
			validation.Field(&asur.IsSerialConsoleSSHKeysEnabled, validation.Nil.Error("configuring this value is no longer supported, update SSH Key Groups to remove Site instead")),
		)
	} else {
		// Request is not from a user with Tenant role, reject updates to fields that can only be set by Tenant
		err = validation.ValidateStruct(&asur,
			validation.Field(&asur.IsSerialConsoleSSHKeysEnabled, validation.Nil.Error(ErrMsgNotConfigurableByProvider)),
		)
	}

	return err
}

type APISiteMachineStats struct {
	Total                  int                       `json:"total"`
	TotalByStatus          map[string]int            `json:"totalByStatus"`
	TotalByHealth          map[string]int            `json:"totalByHealth"`
	TotalByStatusAndHealth map[string]map[string]int `json:"totalByStatusAndHealth"`
	TotalByAllocation      map[string]int            `json:"totalByAllocation"`
}

// NewAPISiteMachineStats creates and returns a new APISiteMachineStats object
func NewAPISiteMachineStats() *APISiteMachineStats {
	return &APISiteMachineStats{
		Total:                  0,
		TotalByStatus:          map[string]int{},
		TotalByHealth:          map[string]int{},
		TotalByStatusAndHealth: map[string]map[string]int{},
		TotalByAllocation: map[string]int{
			MachineStatsAllocatedInUse:    0,
			MachineStatsAllocatedNotInUse: 0,
			MachineStatsUnallocated:       0,
		},
	}
}

// APISite is a data structure to capture information about site at the API layer
type APISite struct {
	// ID is the unique UUID v4 identifier of the site in NICo Cloud
	ID string `json:"id"`
	// Name is the name of the site
	Name string `json:"name"`
	// Description is the description of the site
	Description *string `json:"description"`
	// Org is the NGC organization ID of the infrastructure provider and the org the site belongs to
	Org string `json:"org"`
	// InfrastructureProviderID is the ID of the infrastructure provider who owns the site
	InfrastructureProviderID string `json:"infrastructureProviderId"`
	// InfrastructureProvider is the summary of the InfrastructureProvider
	InfrastructureProvider *APIInfrastructureProviderSummary `json:"infrastructureProvider,omitempty"`
	// SiteControllerVersion is the version of the site controller
	SiteControllerVersion *string `json:"siteControllerVersion"`
	// SiteAgentVersion is the version of the site agent
	SiteAgentVersion *string `json:"siteAgentVersion"`
	// RegistrationToken is the registration token to pair the site with the site controller
	RegistrationToken *string `json:"registrationToken"`
	// RegistrationTokenExpiration is the ISO datetime string for when the registration token expires
	RegistrationTokenExpiration *time.Time `json:"registrationTokenExpiration"`
	// SerialConsoleHostname is the serial console hostname of the site controller
	SerialConsoleHostname *string `json:"serialConsoleHostname"`
	// IsSerialConsoleEnabled is a flag to indicate if serial console is enabled
	IsSerialConsoleEnabled bool `json:"isSerialConsoleEnabled"`
	// SerialConsoleIdleTimeout is the idle timeout for a serial console session
	SerialConsoleIdleTimeout *int `json:"serialConsoleIdleTimeout"`
	// SerialConsoleMaxSessionLength is the maximum session length for a serial console session
	SerialConsoleMaxSessionLength *int `json:"serialConsoleMaxSessionLength"`
	// IsSerialConsoleSSHKeysEnabled indicates if Tenant has enabled serial console access using SSH Keys
	IsSerialConsoleSSHKeysEnabled *bool `json:"isSerialConsoleSSHKeysEnabled,omitempty"`
	// IsOnline is the connection status attribute for Site
	IsOnline bool `json:"isOnline"`
	// Status is the status of the site
	Status string `json:"status"`
	// StatusHistory is the status detail records for the site over time
	StatusHistory []APIStatusDetail `json:"statusHistory"`
	// Created indicates the ISO datetime string for when the site was created
	Created time.Time `json:"created"`
	// Updated indicates the ISO datetime string for when the site was last updated
	Updated time.Time `json:"updated"`
	// Location information about site location
	Location *APISiteLocation `json:"location"`
	// Contact information about site contact
	Contact *APISiteContact `json:"contact"`
	// MachineStats holds machine counts by status for a site
	MachineStats *APISiteMachineStats `json:"machineStats"`
	// GpuStats holds GPU summary stats grouped by GPU type for a site
	GpuStats *[]APIMachineGPUStats `json:"gpuStats"`
	// Capabilities holds the capabilities, currently for use
	// as site-level feature flagging.
	Capabilities *APISiteCapabilities `json:"capabilities"`
}

// APISiteLocation information about site address
type APISiteLocation struct {
	City    string `json:"city"`
	State   string `json:"state"`
	Country string `json:"country"`
}

// APISiteContact information about site contact
type APISiteContact struct {
	Email string `json:"email"`
}

// NewAPISite creates and returns a new APISite object. If TenantSite is not nil, we skip settings attributes that Tenant does not have access to
func NewAPISite(dbs cdbm.Site, dbsds []cdbm.StatusDetail, ts *cdbm.TenantSite) APISite {
	apiSite := APISite{
		ID:                            dbs.ID.String(),
		Name:                          dbs.Name,
		Description:                   dbs.Description,
		Org:                           dbs.Org,
		InfrastructureProviderID:      dbs.InfrastructureProviderID.String(),
		SiteControllerVersion:         dbs.SiteControllerVersion,
		SiteAgentVersion:              dbs.SiteAgentVersion,
		SerialConsoleHostname:         dbs.SerialConsoleHostname,
		IsSerialConsoleEnabled:        dbs.IsSerialConsoleEnabled,
		SerialConsoleIdleTimeout:      dbs.SerialConsoleIdleTimeout,
		SerialConsoleMaxSessionLength: dbs.SerialConsoleMaxSessionLength,
		Capabilities:                  siteConfigToAPISiteCapabilities(dbs.Config),
		IsOnline:                      dbs.Status == cdbm.SiteStatusRegistered,
		Status:                        dbs.Status,
		Created:                       dbs.Created,
		Updated:                       dbs.Updated,
	}

	if dbs.Location != nil {
		apiSite.Location = &APISiteLocation{
			City:    dbs.Location.City,
			State:   dbs.Location.State,
			Country: dbs.Location.Country,
		}
	}

	if dbs.Contact != nil {
		apiSite.Contact = &APISiteContact{
			Email: dbs.Contact.Email,
		}
	}

	if ts == nil {
		// Return Provider specific information
		apiSite.RegistrationToken = dbs.RegistrationToken
		apiSite.RegistrationTokenExpiration = dbs.RegistrationTokenExpiration
	} else {
		// Return Tenant specific information
		apiSite.IsSerialConsoleSSHKeysEnabled = cutil.GetPtr(ts.EnableSerialConsole)
	}

	// Expand relation if available
	if dbs.InfrastructureProvider != nil {
		apiSite.InfrastructureProvider = NewAPIInfrastructureProviderSummary(dbs.InfrastructureProvider)
	}

	apiSite.StatusHistory = []APIStatusDetail{}
	for _, dbsd := range dbsds {
		apiSite.StatusHistory = append(apiSite.StatusHistory, NewAPIStatusDetail(dbsd))
	}

	return apiSite
}

// APISiteCapabilities holds the model of site capabilities
type APISiteCapabilities struct {
	TenantSitePrefix          bool `json:"tenantSitePrefix"`
	NativeNetworking          bool `json:"nativeNetworking"`
	NetworkSecurityGroup      bool `json:"networkSecurityGroup"`
	NVLinkPartition           bool `json:"nvLinkPartition"`
	Flow                      bool `json:"flow"`
	ImageBasedOperatingSystem bool `json:"imageBasedOperatingSystem"`
	VpcSlaac                  bool `json:"vpcSlaac"`
	DPSPowerManagement        bool `json:"dpsPowerManagement"`
}

func siteConfigToAPISiteCapabilities(cfg *cdbm.SiteConfig) *APISiteCapabilities {
	apiCaps := &APISiteCapabilities{}

	if cfg != nil {
		apiCaps.TenantSitePrefix = cfg.TenantSitePrefix
		apiCaps.NativeNetworking = cfg.NativeNetworking
		apiCaps.NetworkSecurityGroup = cfg.NetworkSecurityGroup
		apiCaps.NVLinkPartition = cfg.NVLinkPartition
		apiCaps.Flow = cfg.Flow
		apiCaps.ImageBasedOperatingSystem = cfg.ImageBasedOperatingSystem
		apiCaps.VpcSlaac = cfg.VpcSlaac
		apiCaps.DPSPowerManagement = cfg.DPSPowerManagement
	}

	return apiCaps
}

// APISiteSummary is the data structure to capture API summary of a Site
type APISiteSummary struct {
	// ID is the unique UUID v4 identifier for the Site
	ID string `json:"id"`
	// Name of the Site, only lowercase characters, digits, hyphens and cannot begin/end with hyphen
	Name string `json:"name"`
	// InfrastructureProviderID is the ID of the infrastructure provider who owns the site
	InfrastructureProviderID string `json:"infrastructureProviderId"`
	// InfrastructureProvider is the summary of the InfrastructureProvider
	InfrastructureProvider *APIInfrastructureProviderSummary `json:"infrastructureProvider,omitempty"`
	// IsSerialConsoleEnabled is a flag to indicate if serial console is enabled
	IsSerialConsoleEnabled bool `json:"isSerialConsoleEnabled"`
	// IsOnline is the connection status attribute for Site
	IsOnline bool `json:"isOnline"`
	// Status is the status of the site
	Status string `json:"status"`
	// Capabilities holds the capabilities, currently for use as site-level feature flagging
	Capabilities *APISiteCapabilities `json:"capabilities"`
}

// NewAPISiteSummary accepts a DB layer Site object returns an API layer object
func NewAPISiteSummary(dbst *cdbm.Site) *APISiteSummary {
	ast := APISiteSummary{
		ID:                       dbst.ID.String(),
		Name:                     dbst.Name,
		InfrastructureProviderID: dbst.InfrastructureProviderID.String(),
		IsSerialConsoleEnabled:   dbst.IsSerialConsoleEnabled,
		IsOnline:                 dbst.Status == cdbm.SiteStatusRegistered,
		Status:                   dbst.Status,
		Capabilities:             siteConfigToAPISiteCapabilities(dbst.Config),
	}

	// Expand relation if available
	if dbst.InfrastructureProvider != nil {
		ast.InfrastructureProvider = NewAPIInfrastructureProviderSummary(dbst.InfrastructureProvider)
	}

	return &ast
}

const (
	// SiteConfigVpcIsolationBehaviorMutualIsolation isolates VPCs from each other
	SiteConfigVpcIsolationBehaviorMutualIsolation = "MutualIsolation"
	// SiteConfigVpcIsolationBehaviorOpen applies no isolation between VPCs
	SiteConfigVpcIsolationBehaviorOpen = "Open"

	// SiteConfigDpuAgentUpgradePolicyOff never upgrades the DPU agent
	SiteConfigDpuAgentUpgradePolicyOff = "Off"
	// SiteConfigDpuAgentUpgradePolicyUpOnly upgrades the DPU agent but never downgrades it
	SiteConfigDpuAgentUpgradePolicyUpOnly = "UpOnly"
	// SiteConfigDpuAgentUpgradePolicyUpDown upgrades or downgrades the DPU agent to match Core
	SiteConfigDpuAgentUpgradePolicyUpDown = "UpDown"

	// SiteConfigHostNamingStrategyIPAddress derives a hostname from the interface's IP address
	SiteConfigHostNamingStrategyIPAddress = "IpAddress"
	// SiteConfigHostNamingStrategySerialNumber derives a hostname from the Machine's serial number
	SiteConfigHostNamingStrategySerialNumber = "SerialNumber"
	// SiteConfigHostNamingStrategyMacAddress derives a hostname from each interface's MAC address
	SiteConfigHostNamingStrategyMacAddress = "MacAddress"
	// SiteConfigHostNamingStrategyFun assigns a stable adjective-noun hostname
	SiteConfigHostNamingStrategyFun = "Fun"

	// SiteConfigVpcPeeringPolicyExclusive allows peering only between VPCs with compatible network virtualization
	SiteConfigVpcPeeringPolicyExclusive = "Exclusive"
	// SiteConfigVpcPeeringPolicyMixed is a deprecated value that behaves as Exclusive
	SiteConfigVpcPeeringPolicyMixed = "Mixed"
	// SiteConfigVpcPeeringPolicyNone does not allow VPC peering
	SiteConfigVpcPeeringPolicyNone = "None"

	// SiteConfigComputeAllocationEnforcementWarnOnly never rejects an Instance request and logs what enforcement would do
	SiteConfigComputeAllocationEnforcementWarnOnly = "WarnOnly"
	// SiteConfigComputeAllocationEnforcementEnforceIfPresent enforces only for a Tenant that has Allocations
	SiteConfigComputeAllocationEnforcementEnforceIfPresent = "EnforceIfPresent"
	// SiteConfigComputeAllocationEnforcementAlways rejects an Instance request from a Tenant without Allocations
	SiteConfigComputeAllocationEnforcementAlways = "Always"

	// SiteConfigListenModePlaintextHTTP1 serves the Core gRPC API over plaintext HTTP/1.1
	SiteConfigListenModePlaintextHTTP1 = "PlaintextHttp1"
	// SiteConfigListenModePlaintextHTTP2 serves the Core gRPC API over plaintext HTTP/2
	SiteConfigListenModePlaintextHTTP2 = "PlaintextHttp2"
	// SiteConfigListenModeTLS serves the Core gRPC API over TLS
	SiteConfigListenModeTLS = "Tls"

	// SiteConfigBgpLeafSessionPasswordSiteWide uses one Site-wide password from the credentials store
	SiteConfigBgpLeafSessionPasswordSiteWide = "SiteWide"

	// SiteConfigBmcBackendLibredfish runs BMC operations through libredfish clients
	SiteConfigBmcBackendLibredfish = "Libredfish"
	// SiteConfigBmcBackendDrivers runs BMC operations through the drivers selected for each BMC
	SiteConfigBmcBackendDrivers = "Drivers"

	// SiteConfigSelectedProfilePerformance applies the Performance BIOS profile
	SiteConfigSelectedProfilePerformance = "Performance"
	// SiteConfigSelectedProfilePowerEfficiency applies the PowerEfficiency BIOS profile
	SiteConfigSelectedProfilePowerEfficiency = "PowerEfficiency"

	// SiteConfigBmcVendorLenovo is the Lenovo BMC vendor
	SiteConfigBmcVendorLenovo = "Lenovo"
	// SiteConfigBmcVendorLenovoAMI is the LenovoAMI BMC vendor
	SiteConfigBmcVendorLenovoAMI = "LenovoAMI"
	// SiteConfigBmcVendorGigaComputing is the GigaComputing BMC vendor
	SiteConfigBmcVendorGigaComputing = "GigaComputing"
	// SiteConfigBmcVendorDell is the Dell BMC vendor
	SiteConfigBmcVendorDell = "Dell"
	// SiteConfigBmcVendorSupermicro is the Supermicro BMC vendor
	SiteConfigBmcVendorSupermicro = "Supermicro"
	// SiteConfigBmcVendorHpe is the Hpe BMC vendor
	SiteConfigBmcVendorHpe = "Hpe"
	// SiteConfigBmcVendorNvidia is the Nvidia BMC vendor
	SiteConfigBmcVendorNvidia = "Nvidia"
	// SiteConfigBmcVendorLiteon is the Liteon BMC vendor
	SiteConfigBmcVendorLiteon = "Liteon"
	// SiteConfigBmcVendorDelta is the Delta BMC vendor
	SiteConfigBmcVendorDelta = "Delta"
	// SiteConfigBmcVendorSushy is the Sushy BMC vendor
	SiteConfigBmcVendorSushy = "Sushy"
	// SiteConfigBmcVendorUnknown is a vendor name in the config that Core does not recognize
	SiteConfigBmcVendorUnknown = "Unknown"
)

// APISiteConfig is the site config of NICo Core on a Site: the config Core
// loaded when it started, with secrets removed. It is read-only: a value
// changes only through the config files and a Core restart.
// It mirrors the top-level site config keys Core reports, in camelCase. A
// duration is in whole seconds.
type APISiteConfig struct {
	// Sitename is the human-readable name of the Site, nil when not set
	Sitename *string `json:"sitename"`
	// Asn is the Autonomous System Number DPUs use for BGP routing
	Asn uint32 `json:"asn"`
	// DhcpServers are the DHCP server addresses announced to DPUs
	DhcpServers []string `json:"dhcpServers"`
	// RouteServers are the route server addresses for L2VPN support
	RouteServers []string `json:"routeServers"`
	// EnableRouteServers reports whether route servers are added to DPU routing configs
	EnableRouteServers bool `json:"enableRouteServers"`
	// DenyPrefixes are the prefixes Tenant Instances are blocked from reaching
	DenyPrefixes []string `json:"denyPrefixes"`
	// SiteFabricPrefixes are the prefixes assigned for Tenant use within the Site
	SiteFabricPrefixes []string `json:"siteFabricPrefixes"`
	// MaxSitePrefixesPerTenant is the maximum number of Tenant-managed Site prefixes kept for one Tenant
	MaxSitePrefixesPerTenant uint32 `json:"maxSitePrefixesPerTenant"`
	// VpcIsolationBehavior is the VPC isolation policy, MutualIsolation or Open
	VpcIsolationBehavior string `json:"vpcIsolationBehavior"`
	// InitialDomainName is the domain Core creates when none exists, nil when not set
	InitialDomainName *string `json:"initialDomainName"`
	// InitialDpuAgentUpgradePolicy is the DPU agent upgrade policy Core stores at startup, nil when not set
	InitialDpuAgentUpgradePolicy *string `json:"initialDpuAgentUpgradePolicy"`
	// AttestationEnabled reports whether TPM-based Machine attestation is enabled
	AttestationEnabled bool `json:"attestationEnabled"`
	// NtpServers are the NTP server addresses used for BMC time configuration and announced through DHCP
	NtpServers []string `json:"ntpServers"`
	// Dhcpv6ServerPreference is the DHCPv6 Preference value DPU DHCP servers advertise, nil when not set
	Dhcpv6ServerPreference *uint32 `json:"dhcpv6ServerPreference"`
	// SiteFabricNullRoutes are the blackhole route prefixes the site config declares, nil when the key is not set
	SiteFabricNullRoutes []string `json:"siteFabricNullRoutes"`
	// TenantPrefixOverlapEnabled reports whether Tenant prefix overlap checks are enabled
	TenantPrefixOverlapEnabled bool `json:"tenantPrefixOverlapEnabled"`
	// MaxSitePrefixIsolationRules is the maximum compacted DPU Site prefix input admitted for a new Tenant root
	MaxSitePrefixIsolationRules uint32 `json:"maxSitePrefixIsolationRules"`
	// CommonTenantHostAsn is the ASN Tenants use to peer with the DPU, nil when not set
	CommonTenantHostAsn *uint32 `json:"commonTenantHostAsn"`
	// HostNamingStrategy is how new Machine hostnames are derived
	HostNamingStrategy string `json:"hostNamingStrategy"`
	// VpcPeeringPolicy is the VPC peering creation policy, nil when not set
	VpcPeeringPolicy *string `json:"vpcPeeringPolicy"`
	// VpcPeeringPolicyOnExisting is the activation policy for stored VPC peerings, nil when not set
	VpcPeeringPolicyOnExisting *string `json:"vpcPeeringPolicyOnExisting"`
	// InternetL3Vni is the L3 VNI for FNN VPC Internet connectivity
	InternetL3Vni uint32 `json:"internetL3Vni"`
	// DatacenterAsn is the datacenter ASN FNN uses for route targets
	DatacenterAsn uint32 `json:"datacenterAsn"`
	// SiteGlobalVpcVni is the VNI every VRF shares, nil when not set
	SiteGlobalVpcVni *uint32 `json:"siteGlobalVpcVni"`
	// DefaultTenantRoutingProfileType is the routing profile assigned to a Tenant when it is created
	DefaultTenantRoutingProfileType string `json:"defaultTenantRoutingProfileType"`
	// DhcpLeaseExpiryHandling reports whether Core releases an IP address when its DHCP lease expires
	DhcpLeaseExpiryHandling bool `json:"dhcpLeaseExpiryHandling"`
	// ComputeAllocationEnforcement is how compute Allocations are enforced on new Instance requests
	ComputeAllocationEnforcement string `json:"computeAllocationEnforcement"`
	// BmcRotationEnabled reports whether a Ready host rotates its BMC credentials without being forced
	BmcRotationEnabled bool `json:"bmcRotationEnabled"`
	// UefiRotationEnabled reports whether a Ready host rotates its UEFI credentials without being forced
	UefiRotationEnabled bool `json:"uefiRotationEnabled"`
	// NicLockdownIkmRotationEnabled reports whether SuperNIC lockdown keys migrate to a staged IKM version
	NicLockdownIkmRotationEnabled bool `json:"nicLockdownIkmRotationEnabled"`
	// BmcFactoryResetOnInstanceTerminationEnabled reports whether Tenant release factory-resets the host BMC
	BmcFactoryResetOnInstanceTerminationEnabled bool `json:"bmcFactoryResetOnInstanceTerminationEnabled"`
	// TpmRequired reports whether Machine registration requires a TPM module
	TpmRequired bool `json:"tpmRequired"`
	// Listen is the socket address the Core gRPC API server listens on
	Listen string `json:"listen"`
	// ListenOnly reports whether Core only serves connections and runs no background services
	ListenOnly bool `json:"listenOnly"`
	// ListenMode is the transport mode of the Core gRPC API server
	ListenMode string `json:"listenMode"`
	// MaxDatabaseConnections is the maximum size of the database connection pool
	MaxDatabaseConnections uint32 `json:"maxDatabaseConnections"`
	// DatabasePoolAcquireTimeout is how long a caller may wait for a pooled database connection, in seconds
	DatabasePoolAcquireTimeout int64 `json:"databasePoolAcquireTimeout"`
	// DatabasePoolIdleTimeout is how long a pooled database connection may sit unused, in seconds
	DatabasePoolIdleTimeout int64 `json:"databasePoolIdleTimeout"`
	// DatabasePoolMaxLifetime is the maximum age of a pooled database connection, in seconds
	DatabasePoolMaxLifetime int64 `json:"databasePoolMaxLifetime"`
	// DatabaseStartupRetryTimeout is how long Core retries the first database connection at startup, in seconds
	DatabaseStartupRetryTimeout int64 `json:"databaseStartupRetryTimeout"`
	// AdminLockAdmissionPermits is the number of permits in front of the admin-segment advisory locks, nil when not set
	AdminLockAdmissionPermits *uint64 `json:"adminLockAdmissionPermits"`
	// MaxFindByIDs is the maximum number of IDs or names one find-by-IDs style request accepts
	MaxFindByIDs uint32 `json:"maxFindByIds"`
	// DenyUnknownFields reports whether an unknown config field prevents startup
	DenyUnknownFields bool `json:"denyUnknownFields"`
	// InitialObjectsFile is the path of the file that seeds the database, nil when not set
	InitialObjectsFile *string `json:"initialObjectsFile"`
	// ShutdownTimeout is how long Core waits for a graceful shutdown, in seconds
	ShutdownTimeout int64 `json:"shutdownTimeout"`
	// EnableAdminUI reports whether Core serves the admin web UI
	EnableAdminUI bool `json:"enableAdminUi"`
	// BypassRbac reports whether role-based access control enforcement is disabled in Core
	BypassRbac bool `json:"bypassRbac"`
	// BgpLeafSessionPassword is the password source for leaf ToR BGP sessions, nil when not set
	BgpLeafSessionPassword *string `json:"bgpLeafSessionPassword"`
	// MetricsEndpoint is the socket address that serves Prometheus metrics, nil when not set
	MetricsEndpoint *string `json:"metricsEndpoint"`
	// AltMetricPrefix is the alternative metric prefix emitted alongside the default one, nil when not set
	AltMetricPrefix *string `json:"altMetricPrefix"`
	// PanicOnEarlyTaskReturn reports whether Core panics when a background task finishes before shutdown
	PanicOnEarlyTaskReturn bool `json:"panicOnEarlyTaskReturn"`
	// DpuIpmiToolImpl is the IPMI tool implementation for DPU power control, nil when not set
	DpuIpmiToolImpl *string `json:"dpuIpmiToolImpl"`
	// DpuNetworkMonitorPingerType is the pinger the DPU network monitor uses, nil when not set
	DpuNetworkMonitorPingerType *string `json:"dpuNetworkMonitorPingerType"`
	// BmcSessionLockoutThreshold is the number of consecutive BMC login failures after which Core stops trying
	BmcSessionLockoutThreshold uint32 `json:"bmcSessionLockoutThreshold"`
	// BmcMaxSessionsPerCaller is the maximum number of outstanding Redfish sessions per calling service on one BMC
	BmcMaxSessionsPerCaller uint64 `json:"bmcMaxSessionsPerCaller"`
	// BmcBackend is the client BMC operations run through
	BmcBackend string `json:"bmcBackend"`
	// SSHConsoleURL is the endpoint of the SSH console service, nil when not set
	SSHConsoleURL *string `json:"sshConsoleUrl"`
	// DpuIpmiRebootAttempts is the number of attempts per IPMI command, nil when not set
	DpuIpmiRebootAttempts *uint32 `json:"dpuIpmiRebootAttempts"`
	// MachineUpdateRunInterval is the interval at which Core checks for Machine updates, in seconds, nil when not set
	MachineUpdateRunInterval *uint64 `json:"machineUpdateRunInterval"`
	// RetainedBootInterfaceWindow is how long a retained boot interface pair stays applicable, in seconds, nil when not set
	RetainedBootInterfaceWindow *int64 `json:"retainedBootInterfaceWindow"`
	// MinDpuFunctioningLinks is the minimum number of established DPU ToR BGP links, nil when not set
	MinDpuFunctioningLinks *uint32 `json:"minDpuFunctioningLinks"`
	// AllowBmcBasicAuthFallback reports whether Core may return a user name and password for a BMC without a session service
	AllowBmcBasicAuthFallback bool `json:"allowBmcBasicAuthFallback"`
	// AllowInsecureDiscovery reports whether Machine discovery trusts the interface ID the caller supplies
	AllowInsecureDiscovery bool `json:"allowInsecureDiscovery"`
	// ScoutBootInterfaceCorrectionEnabled reports whether Core may correct a recorded boot interface selection
	ScoutBootInterfaceCorrectionEnabled bool `json:"scoutBootInterfaceCorrectionEnabled"`
	// MaintenanceEndBootConfigRecheckEnabled is the value of the key of the same name
	MaintenanceEndBootConfigRecheckEnabled bool `json:"maintenanceEndBootConfigRecheckEnabled"`
	// SetHTTPBootURIForVendors are the BMC vendors for which Core pins the UEFI HTTP boot URL on the BMC
	SetHTTPBootURIForVendors []string `json:"setHttpBootUriForVendors"`
	// X86PxeBootURLOverride overrides the PXE boot URL on x86 Machines, nil when not set
	X86PxeBootURLOverride *string `json:"x86PxeBootUrlOverride"`
	// ArmPxeBootURLOverride overrides the PXE boot URL on ARM Machines, nil when not set
	ArmPxeBootURLOverride *string `json:"armPxeBootUrlOverride"`
	// PxePublicBaseURL is the base URL for Scout firmware downloads, used when NicoPxeServiceURL is nil or empty
	PxePublicBaseURL string `json:"pxePublicBaseUrl"`
	// NicoPxeServiceURL is the PXE service URL for Scout firmware downloads and DPU DHCP configuration, nil when not set
	NicoPxeServiceURL *string `json:"nicoPxeServiceUrl"`
	// ExternalAPIURL is the API URL handed to hosts on the static-assignments segment, nil when not set
	ExternalAPIURL *string `json:"externalApiUrl"`
	// ExternalPxeURL is the PXE URL handed to hosts on the static-assignments segment, nil when not set
	ExternalPxeURL *string `json:"externalPxeUrl"`
	// ExternalStaticPxeURL is the static PXE URL handed to hosts on the static-assignments segment, nil when not set
	ExternalStaticPxeURL *string `json:"externalStaticPxeUrl"`
	// SelectedProfile is the BIOS profile type applied to a Machine without a per-model override
	SelectedProfile string `json:"selectedProfile"`
	// IbConfig holds the InfiniBand fabric management settings, nil when the config has none
	IbConfig *APISiteConfigIbConfig `json:"ibConfig"`
	// IbFabrics are the declared InfiniBand fabrics, sorted by name
	IbFabrics []APISiteConfigIbFabric `json:"ibFabrics"`
	// Pools are the declared resource pools, sorted by name
	Pools []APISiteConfigPool `json:"pools"`
	// ResourcePoolBackends are the named resource pool backends, sorted by name
	ResourcePoolBackends []APISiteConfigResourcePoolBackend `json:"resourcePoolBackends"`
	// Networks are the network segments declared for creation at startup, sorted by name
	Networks []APISiteConfigNetwork `json:"networks"`
	// Vpcs are the VPCs declared for creation at startup, sorted by name
	Vpcs []APISiteConfigVpc `json:"vpcs"`
	// Fnn holds the Fabric Nearest Neighbor settings, nil when the config has none
	Fnn *APISiteConfigFnn `json:"fnn"`
	// NetworkSecurityGroup holds the Network Security Group settings
	NetworkSecurityGroup APISiteConfigNetworkSecurityGroup `json:"networkSecurityGroup"`
}

// NewAPISiteConfig maps the SiteConfig reported by a Site's Core onto the REST
// model. A list Core reports as empty stays an empty list, never null.
func NewAPISiteConfig(siteConfig *corev1.SiteConfig) *APISiteConfig {
	var initialDpuAgentUpgradePolicy *string
	if siteConfig.InitialDpuAgentUpgradePolicy != nil {
		policy := siteConfigDpuAgentUpgradePolicyFromProto(siteConfig.GetInitialDpuAgentUpgradePolicy())
		initialDpuAgentUpgradePolicy = &policy
	}

	// A nil list means the config does not set the key. A declared list
	// stays a list even when it is empty.
	var siteFabricNullRoutes []string
	if siteConfig.GetSiteFabricNullRoutes() != nil {
		siteFabricNullRoutes = append([]string{}, siteConfig.GetSiteFabricNullRoutes().GetItems()...)
	}

	var vpcPeeringPolicy *string
	if siteConfig.VpcPeeringPolicy != nil {
		policy := siteConfigVpcPeeringPolicyFromProto(siteConfig.GetVpcPeeringPolicy())
		vpcPeeringPolicy = &policy
	}

	var vpcPeeringPolicyOnExisting *string
	if siteConfig.VpcPeeringPolicyOnExisting != nil {
		policy := siteConfigVpcPeeringPolicyFromProto(siteConfig.GetVpcPeeringPolicyOnExisting())
		vpcPeeringPolicyOnExisting = &policy
	}

	var bgpLeafSessionPassword *string
	if siteConfig.BgpLeafSessionPassword != nil {
		source := siteConfigBgpLeafSessionPasswordFromProto(siteConfig.GetBgpLeafSessionPassword())
		bgpLeafSessionPassword = &source
	}

	var retainedBootInterfaceWindow *int64
	if siteConfig.RetainedBootInterfaceWindow != nil {
		seconds := siteConfig.GetRetainedBootInterfaceWindow().GetSeconds()
		retainedBootInterfaceWindow = &seconds
	}

	return &APISiteConfig{
		Sitename:                                    siteConfig.Sitename,
		Asn:                                         siteConfig.GetAsn(),
		DhcpServers:                                 append([]string{}, siteConfig.GetDhcpServers()...),
		RouteServers:                                append([]string{}, siteConfig.GetRouteServers()...),
		EnableRouteServers:                          siteConfig.GetEnableRouteServers(),
		DenyPrefixes:                                append([]string{}, siteConfig.GetDenyPrefixes()...),
		SiteFabricPrefixes:                          append([]string{}, siteConfig.GetSiteFabricPrefixes()...),
		MaxSitePrefixesPerTenant:                    siteConfig.GetMaxSitePrefixesPerTenant(),
		VpcIsolationBehavior:                        siteConfigVpcIsolationBehaviorFromProto(siteConfig.GetVpcIsolationBehavior()),
		InitialDomainName:                           siteConfig.InitialDomainName,
		InitialDpuAgentUpgradePolicy:                initialDpuAgentUpgradePolicy,
		AttestationEnabled:                          siteConfig.GetAttestationEnabled(),
		NtpServers:                                  append([]string{}, siteConfig.GetNtpServers()...),
		Dhcpv6ServerPreference:                      siteConfig.Dhcpv6ServerPreference,
		SiteFabricNullRoutes:                        siteFabricNullRoutes,
		TenantPrefixOverlapEnabled:                  siteConfig.GetTenantPrefixOverlapEnabled(),
		MaxSitePrefixIsolationRules:                 siteConfig.GetMaxSitePrefixIsolationRules(),
		CommonTenantHostAsn:                         siteConfig.CommonTenantHostAsn,
		HostNamingStrategy:                          siteConfigHostNamingStrategyFromProto(siteConfig.GetHostNamingStrategy()),
		VpcPeeringPolicy:                            vpcPeeringPolicy,
		VpcPeeringPolicyOnExisting:                  vpcPeeringPolicyOnExisting,
		InternetL3Vni:                               siteConfig.GetInternetL3Vni(),
		DatacenterAsn:                               siteConfig.GetDatacenterAsn(),
		SiteGlobalVpcVni:                            siteConfig.SiteGlobalVpcVni,
		DefaultTenantRoutingProfileType:             siteConfig.GetDefaultTenantRoutingProfileType(),
		DhcpLeaseExpiryHandling:                     siteConfig.GetDhcpLeaseExpiryHandling(),
		ComputeAllocationEnforcement:                siteConfigComputeAllocationEnforcementFromProto(siteConfig.GetComputeAllocationEnforcement()),
		BmcRotationEnabled:                          siteConfig.GetBmcRotationEnabled(),
		UefiRotationEnabled:                         siteConfig.GetUefiRotationEnabled(),
		NicLockdownIkmRotationEnabled:               siteConfig.GetNicLockdownIkmRotationEnabled(),
		BmcFactoryResetOnInstanceTerminationEnabled: siteConfig.GetBmcFactoryResetOnInstanceTerminationEnabled(),
		TpmRequired:                                 siteConfig.GetTpmRequired(),
		Listen:                                      siteConfig.GetListen(),
		ListenOnly:                                  siteConfig.GetListenOnly(),
		ListenMode:                                  siteConfigListenModeFromProto(siteConfig.GetListenMode()),
		MaxDatabaseConnections:                      siteConfig.GetMaxDatabaseConnections(),
		DatabasePoolAcquireTimeout:                  siteConfig.GetDatabasePoolAcquireTimeout().GetSeconds(),
		DatabasePoolIdleTimeout:                     siteConfig.GetDatabasePoolIdleTimeout().GetSeconds(),
		DatabasePoolMaxLifetime:                     siteConfig.GetDatabasePoolMaxLifetime().GetSeconds(),
		DatabaseStartupRetryTimeout:                 siteConfig.GetDatabaseStartupRetryTimeout().GetSeconds(),
		AdminLockAdmissionPermits:                   siteConfig.AdminLockAdmissionPermits,
		MaxFindByIDs:                                siteConfig.GetMaxFindByIds(),
		DenyUnknownFields:                           siteConfig.GetDenyUnknownFields(),
		InitialObjectsFile:                          siteConfig.InitialObjectsFile,
		ShutdownTimeout:                             siteConfig.GetShutdownTimeout().GetSeconds(),
		EnableAdminUI:                               siteConfig.GetEnableAdminUi(),
		BypassRbac:                                  siteConfig.GetBypassRbac(),
		BgpLeafSessionPassword:                      bgpLeafSessionPassword,
		MetricsEndpoint:                             siteConfig.MetricsEndpoint,
		AltMetricPrefix:                             siteConfig.AltMetricPrefix,
		PanicOnEarlyTaskReturn:                      siteConfig.GetPanicOnEarlyTaskReturn(),
		DpuIpmiToolImpl:                             siteConfig.DpuIpmiToolImpl,
		DpuNetworkMonitorPingerType:                 siteConfig.DpuNetworkMonitorPingerType,
		BmcSessionLockoutThreshold:                  siteConfig.GetBmcSessionLockoutThreshold(),
		BmcMaxSessionsPerCaller:                     siteConfig.GetBmcMaxSessionsPerCaller(),
		BmcBackend:                                  siteConfigBmcBackendFromProto(siteConfig.GetBmcBackend()),
		SSHConsoleURL:                               siteConfig.SshConsoleUrl,
		DpuIpmiRebootAttempts:                       siteConfig.DpuIpmiRebootAttempts,
		MachineUpdateRunInterval:                    siteConfig.MachineUpdateRunInterval,
		RetainedBootInterfaceWindow:                 retainedBootInterfaceWindow,
		MinDpuFunctioningLinks:                      siteConfig.MinDpuFunctioningLinks,
		AllowBmcBasicAuthFallback:                   siteConfig.GetAllowBmcBasicAuthFallback(),
		AllowInsecureDiscovery:                      siteConfig.GetAllowInsecureDiscovery(),
		ScoutBootInterfaceCorrectionEnabled:         siteConfig.GetScoutBootInterfaceCorrectionEnabled(),
		MaintenanceEndBootConfigRecheckEnabled:      siteConfig.GetMaintenanceEndBootConfigRecheckEnabled(),
		SetHTTPBootURIForVendors:                    siteConfigBmcVendorsFromProto(siteConfig.GetSetHttpBootUriForVendors()),
		X86PxeBootURLOverride:                       siteConfig.X86PxeBootUrlOverride,
		ArmPxeBootURLOverride:                       siteConfig.ArmPxeBootUrlOverride,
		PxePublicBaseURL:                            siteConfig.GetPxePublicBaseUrl(),
		NicoPxeServiceURL:                           siteConfig.NicoPxeServiceUrl,
		ExternalAPIURL:                              siteConfig.ExternalApiUrl,
		ExternalPxeURL:                              siteConfig.ExternalPxeUrl,
		ExternalStaticPxeURL:                        siteConfig.ExternalStaticPxeUrl,
		SelectedProfile:                             siteConfigSelectedProfileFromProto(siteConfig.GetSelectedProfile()),
		IbConfig:                                    newAPISiteConfigIbConfig(siteConfig.GetIbConfig()),
		IbFabrics:                                   newAPISiteConfigIbFabrics(siteConfig.GetIbFabrics()),
		Pools:                                       newAPISiteConfigPools(siteConfig.GetPools()),
		ResourcePoolBackends:                        newAPISiteConfigResourcePoolBackends(siteConfig.GetResourcePoolBackends()),
		Networks:                                    newAPISiteConfigNetworks(siteConfig.GetNetworks()),
		Vpcs:                                        newAPISiteConfigVpcs(siteConfig.GetVpcs()),
		Fnn:                                         newAPISiteConfigFnn(siteConfig.GetFnn()),
		NetworkSecurityGroup:                        newAPISiteConfigNetworkSecurityGroup(siteConfig.GetNetworkSecurityGroup()),
	}
}

// siteConfigVpcIsolationBehaviorFromProto returns the REST name of a VPC
// isolation policy. A value this REST version does not know is returned under
// its Core name, so a newer Core never has its policy reported as another one.
func siteConfigVpcIsolationBehaviorFromProto(behavior corev1.VpcIsolationBehaviorType) string {
	switch behavior {
	case corev1.VpcIsolationBehaviorType_VPC_ISOLATION_MUTUAL:
		return SiteConfigVpcIsolationBehaviorMutualIsolation
	case corev1.VpcIsolationBehaviorType_VPC_ISOLATION_OPEN:
		return SiteConfigVpcIsolationBehaviorOpen
	default:
		return behavior.String()
	}
}

// siteConfigDpuAgentUpgradePolicyFromProto returns the REST name of a DPU
// agent upgrade policy. An unknown value is returned under its Core name.
func siteConfigDpuAgentUpgradePolicyFromProto(policy corev1.AgentUpgradePolicy) string {
	switch policy {
	case corev1.AgentUpgradePolicy_OFF:
		return SiteConfigDpuAgentUpgradePolicyOff
	case corev1.AgentUpgradePolicy_UP_ONLY:
		return SiteConfigDpuAgentUpgradePolicyUpOnly
	case corev1.AgentUpgradePolicy_UP_DOWN:
		return SiteConfigDpuAgentUpgradePolicyUpDown
	default:
		return policy.String()
	}
}

// siteConfigHostNamingStrategyFromProto returns the REST name of a host naming
// strategy. An unknown value is returned under its Core name.
func siteConfigHostNamingStrategyFromProto(strategy corev1.HostNamingStrategy) string {
	switch strategy {
	case corev1.HostNamingStrategy_HOST_NAMING_STRATEGY_IP_ADDRESS:
		return SiteConfigHostNamingStrategyIPAddress
	case corev1.HostNamingStrategy_HOST_NAMING_STRATEGY_SERIAL_NUMBER:
		return SiteConfigHostNamingStrategySerialNumber
	case corev1.HostNamingStrategy_HOST_NAMING_STRATEGY_MAC_ADDRESS:
		return SiteConfigHostNamingStrategyMacAddress
	case corev1.HostNamingStrategy_HOST_NAMING_STRATEGY_FUN:
		return SiteConfigHostNamingStrategyFun
	default:
		return strategy.String()
	}
}

// siteConfigVpcPeeringPolicyFromProto returns the REST name of a VPC peering
// policy. An unknown value is returned under its Core name.
func siteConfigVpcPeeringPolicyFromProto(policy corev1.VpcPeeringPolicy) string {
	switch policy {
	case corev1.VpcPeeringPolicy_VPC_PEERING_POLICY_EXCLUSIVE:
		return SiteConfigVpcPeeringPolicyExclusive
	case corev1.VpcPeeringPolicy_VPC_PEERING_POLICY_MIXED:
		return SiteConfigVpcPeeringPolicyMixed
	case corev1.VpcPeeringPolicy_VPC_PEERING_POLICY_NONE:
		return SiteConfigVpcPeeringPolicyNone
	default:
		return policy.String()
	}
}

// siteConfigComputeAllocationEnforcementFromProto returns the REST name of a
// compute Allocation enforcement mode. An unknown value is returned under its
// Core name.
func siteConfigComputeAllocationEnforcementFromProto(enforcement corev1.ComputeAllocationEnforcement) string {
	switch enforcement {
	case corev1.ComputeAllocationEnforcement_COMPUTE_ALLOCATION_ENFORCEMENT_WARN_ONLY:
		return SiteConfigComputeAllocationEnforcementWarnOnly
	case corev1.ComputeAllocationEnforcement_COMPUTE_ALLOCATION_ENFORCEMENT_ENFORCE_IF_PRESENT:
		return SiteConfigComputeAllocationEnforcementEnforceIfPresent
	case corev1.ComputeAllocationEnforcement_COMPUTE_ALLOCATION_ENFORCEMENT_ALWAYS:
		return SiteConfigComputeAllocationEnforcementAlways
	default:
		return enforcement.String()
	}
}

// siteConfigListenModeFromProto returns the REST name of a listen mode. An
// unknown value is returned under its Core name.
func siteConfigListenModeFromProto(mode corev1.ListenMode) string {
	switch mode {
	case corev1.ListenMode_LISTEN_MODE_PLAINTEXT_HTTP1:
		return SiteConfigListenModePlaintextHTTP1
	case corev1.ListenMode_LISTEN_MODE_PLAINTEXT_HTTP2:
		return SiteConfigListenModePlaintextHTTP2
	case corev1.ListenMode_LISTEN_MODE_TLS:
		return SiteConfigListenModeTLS
	default:
		return mode.String()
	}
}

// siteConfigBgpLeafSessionPasswordFromProto returns the REST name of a leaf
// BGP session password source. An unknown value is returned under its Core
// name.
func siteConfigBgpLeafSessionPasswordFromProto(source corev1.BgpLeafSessionPassword) string {
	switch source {
	case corev1.BgpLeafSessionPassword_BGP_LEAF_SESSION_PASSWORD_SITE_WIDE:
		return SiteConfigBgpLeafSessionPasswordSiteWide
	default:
		return source.String()
	}
}

// siteConfigBmcBackendFromProto returns the REST name of a BMC backend. An
// unknown value is returned under its Core name.
func siteConfigBmcBackendFromProto(backend corev1.BmcBackend) string {
	switch backend {
	case corev1.BmcBackend_BMC_BACKEND_LIBREDFISH:
		return SiteConfigBmcBackendLibredfish
	case corev1.BmcBackend_BMC_BACKEND_DRIVERS:
		return SiteConfigBmcBackendDrivers
	default:
		return backend.String()
	}
}

// siteConfigBmcVendorsFromProto returns the REST names of BMC vendors. The
// list is empty, not nil, when there are none.
func siteConfigBmcVendorsFromProto(vendors []corev1.BmcVendor) []string {
	names := make([]string, 0, len(vendors))
	for _, vendor := range vendors {
		names = append(names, siteConfigBmcVendorFromProto(vendor))
	}
	return names
}

// siteConfigBmcVendorFromProto returns the REST name of a BMC vendor. An
// unknown value is returned under its Core name.
func siteConfigBmcVendorFromProto(vendor corev1.BmcVendor) string {
	switch vendor {
	case corev1.BmcVendor_BMC_VENDOR_LENOVO:
		return SiteConfigBmcVendorLenovo
	case corev1.BmcVendor_BMC_VENDOR_LENOVO_AMI:
		return SiteConfigBmcVendorLenovoAMI
	case corev1.BmcVendor_BMC_VENDOR_GIGA_COMPUTING:
		return SiteConfigBmcVendorGigaComputing
	case corev1.BmcVendor_BMC_VENDOR_DELL:
		return SiteConfigBmcVendorDell
	case corev1.BmcVendor_BMC_VENDOR_SUPERMICRO:
		return SiteConfigBmcVendorSupermicro
	case corev1.BmcVendor_BMC_VENDOR_HPE:
		return SiteConfigBmcVendorHpe
	case corev1.BmcVendor_BMC_VENDOR_NVIDIA:
		return SiteConfigBmcVendorNvidia
	case corev1.BmcVendor_BMC_VENDOR_LITEON:
		return SiteConfigBmcVendorLiteon
	case corev1.BmcVendor_BMC_VENDOR_DELTA:
		return SiteConfigBmcVendorDelta
	case corev1.BmcVendor_BMC_VENDOR_SUSHY:
		return SiteConfigBmcVendorSushy
	case corev1.BmcVendor_BMC_VENDOR_UNKNOWN:
		return SiteConfigBmcVendorUnknown
	default:
		return vendor.String()
	}
}

// siteConfigSelectedProfileFromProto returns the REST name of a BIOS profile
// type. An unknown value is returned under its Core name.
func siteConfigSelectedProfileFromProto(profile corev1.BiosProfileType) string {
	switch profile {
	case corev1.BiosProfileType_BIOS_PROFILE_TYPE_PERFORMANCE:
		return SiteConfigSelectedProfilePerformance
	case corev1.BiosProfileType_BIOS_PROFILE_TYPE_POWER_EFFICIENCY:
		return SiteConfigSelectedProfilePowerEfficiency
	default:
		return profile.String()
	}
}

const (
	// SiteConfigPoolTypeInteger is a pool of integers, such as VNIs
	SiteConfigPoolTypeInteger = "Integer"
	// SiteConfigPoolTypeIpv4 is a pool of IPv4 addresses
	SiteConfigPoolTypeIpv4 = "Ipv4"
	// SiteConfigPoolTypeIpv6 is a pool of IPv6 addresses
	SiteConfigPoolTypeIpv6 = "Ipv6"
	// SiteConfigPoolTypeIpv6Prefix is a pool of IPv6 prefixes
	SiteConfigPoolTypeIpv6Prefix = "Ipv6Prefix"

	// SiteConfigResourcePoolBackendTypeIntegrated allocates from Core's own database
	SiteConfigResourcePoolBackendTypeIntegrated = "Integrated"
	// SiteConfigResourcePoolBackendTypeGrpc allocates through a remote gRPC service
	SiteConfigResourcePoolBackendTypeGrpc = "Grpc"

	// SiteConfigIbFabricAuthClientCertificate authenticates to UFM with Core's client certificate
	SiteConfigIbFabricAuthClientCertificate = "ClientCertificate"
	// SiteConfigIbFabricAuthToken authenticates to UFM with the stored UFM credential as a token
	SiteConfigIbFabricAuthToken = "Token"

	// SiteConfigNetworkTypeAdmin is the admin network segment
	SiteConfigNetworkTypeAdmin = "Admin"
	// SiteConfigNetworkTypeUnderlay is an underlay network segment
	SiteConfigNetworkTypeUnderlay = "Underlay"
	// SiteConfigNetworkTypeHostInband is a network segment hosts reach in-band
	SiteConfigNetworkTypeHostInband = "HostInband"

	// SiteConfigNetworkAllocationStrategyDynamic hands out addresses from the segment's pool
	SiteConfigNetworkAllocationStrategyDynamic = "Dynamic"
	// SiteConfigNetworkAllocationStrategyReserved serves only reserved addresses
	SiteConfigNetworkAllocationStrategyReserved = "Reserved"

	// SiteConfigPrefixMatchTypeGe matches the prefix and every more specific prefix it contains
	SiteConfigPrefixMatchTypeGe = "Ge"
	// SiteConfigPrefixMatchTypeLe matches contained prefixes up to maxPrefixLength
	SiteConfigPrefixMatchTypeLe = "Le"
	// SiteConfigPrefixMatchTypeExact matches only the prefix itself
	SiteConfigPrefixMatchTypeExact = "Exact"
)

// APISiteConfigRange is one declared range of pool values. Both bounds are
// part of the range.
type APISiteConfigRange struct {
	// First is the first value of the range
	First string `json:"first"`
	// Last is the last value of the range
	Last string `json:"last"`
	// AutoAssign is true when Core hands out values of the range on its own
	AutoAssign bool `json:"autoAssign"`
}

// APISiteConfigIbConfig holds the InfiniBand fabric management settings.
type APISiteConfigIbConfig struct {
	// MaxPartitionPerTenant is the maximum number of InfiniBand Partitions per Tenant
	MaxPartitionPerTenant int32 `json:"maxPartitionPerTenant"`
	// Enabled is true when Core manages InfiniBand fabrics
	Enabled bool `json:"enabled"`
	// AllowInsecure is true when a fabric configuration that does not meet the Tenant isolation requirements is accepted
	AllowInsecure bool `json:"allowInsecure"`
	// Mtu is the maximum transmission unit of fabric traffic in KiB
	Mtu int32 `json:"mtu"`
	// RateLimit is the rate limit of fabric traffic in Gb/s
	RateLimit int32 `json:"rateLimit"`
	// ServiceLevel is the quality of service level of InfiniBand packets
	ServiceLevel int32 `json:"serviceLevel"`
	// FabricMonitorRunInterval is the interval between fabric monitor runs in seconds
	FabricMonitorRunInterval int64 `json:"fabricMonitorRunInterval"`
}

// APISiteConfigIbFabric is one declared InfiniBand fabric.
type APISiteConfigIbFabric struct {
	// Name is the name of the fabric
	Name string `json:"name"`
	// Endpoints are the UFM endpoint addresses of the fabric
	Endpoints []string `json:"endpoints"`
	// Pkeys are the declared PKey ranges of the fabric
	Pkeys []APISiteConfigRange `json:"pkeys"`
	// Backend is the name of the resource pool backend that allocates the fabric's PKeys, nil when not set
	Backend *string `json:"backend"`
	// RemotePool is the name the backend knows the PKey pool by, nil when not set
	RemotePool *string `json:"remotePool"`
	// Auth is how Core authenticates to the fabric's UFM endpoints, nil when not set
	Auth *string `json:"auth"`
}

// APISiteConfigPool is one declared resource pool.
type APISiteConfigPool struct {
	// Name is the name of the pool
	Name string `json:"name"`
	// Type is the type of the values the pool holds
	Type string `json:"type"`
	// Ranges are the declared value ranges of the pool
	Ranges []APISiteConfigRange `json:"ranges"`
	// Prefix is the prefix whose addresses the pool holds, nil when the pool declares ranges
	Prefix *string `json:"prefix"`
	// DelegatePrefixLen is the length of the prefixes an IPv6 prefix pool delegates, nil when not set
	DelegatePrefixLen *uint32 `json:"delegatePrefixLen"`
	// Backend is the name of the resource pool backend that allocates the pool's values, nil when not set
	Backend *string `json:"backend"`
	// RemotePool is the name the backend knows the pool by, nil when not set
	RemotePool *string `json:"remotePool"`
}

// APISiteConfigResourcePoolBackend is one named resource pool backend.
type APISiteConfigResourcePoolBackend struct {
	// Name is the name of the backend
	Name string `json:"name"`
	// Type is the allocator the backend uses
	Type string `json:"type"`
	// Endpoint is the origin of the remote allocator, nil for an Integrated backend
	Endpoint *string `json:"endpoint"`
	// TLS names the TLS files for the connection to the remote allocator, nil when not set
	TLS *APISiteConfigResourcePoolTLS `json:"tls"`
}

// APISiteConfigResourcePoolTLS names the TLS files of a resource pool backend.
// It holds file paths, never file contents.
type APISiteConfigResourcePoolTLS struct {
	// CaCertFile is the path of the CA bundle that validates the remote allocator, nil when not set
	CaCertFile *string `json:"caCertFile"`
	// ClientCertFile is the path of the client certificate chain, nil when not set
	ClientCertFile *string `json:"clientCertFile"`
	// ClientKeyFile is the path of the client private key, nil when not set
	ClientKeyFile *string `json:"clientKeyFile"`
}

// APISiteConfigNetwork is one network segment declared for creation at startup.
type APISiteConfigNetwork struct {
	// Name is the name of the network segment
	Name string `json:"name"`
	// Type is the type of the network segment
	Type string `json:"type"`
	// Prefix is the prefix of the segment in CIDR notation
	Prefix string `json:"prefix"`
	// PrefixV6 is the IPv6 prefix of a dual-stack segment, nil when not set
	PrefixV6 *string `json:"prefixV6"`
	// Gateway is the gateway address of the prefix, nil when not set
	Gateway *string `json:"gateway"`
	// Dhcpv6LinkAddress is the DHCPv6 relay link address that identifies the segment, nil when not set
	Dhcpv6LinkAddress *string `json:"dhcpv6LinkAddress"`
	// Mtu is the maximum transmission unit of the segment in bytes
	Mtu int32 `json:"mtu"`
	// ReserveFirst is the number of addresses skipped at the start of the prefix
	ReserveFirst int32 `json:"reserveFirst"`
	// AllocationStrategy is how DHCP hands out addresses on the segment
	AllocationStrategy string `json:"allocationStrategy"`
	// InferSlaacEui64Addresses is true when Core infers modified EUI-64 SLAAC addresses for stateless DHCPv6 clients
	InferSlaacEui64Addresses bool `json:"inferSlaacEui64Addresses"`
	// VpcName is the name of the declared VPC the segment is attached to, nil when not set
	VpcName *string `json:"vpcName"`
}

// APISiteConfigVpc is one VPC declared for creation at startup.
type APISiteConfigVpc struct {
	// Name is the name of the VPC
	Name string `json:"name"`
	// OrganizationID is the organization that owns the VPC, nil when not set
	OrganizationID *string `json:"organizationId"`
	// NetworkVirtualizationType is the network virtualization type of the VPC
	NetworkVirtualizationType string `json:"networkVirtualizationType"`
	// RoutingProfileType is the name of the routing profile the VPC uses, nil when not set
	RoutingProfileType *string `json:"routingProfileType"`
	// RoutingProfileOverrides are the routing-profile properties set directly on the VPC, nil when not set
	RoutingProfileOverrides *APISiteConfigVpcRoutingProfileOverrides `json:"routingProfileOverrides"`
	// Vni is the VNI requested for the VPC, nil when Core allocates one
	Vni *int32 `json:"vni"`
}

// APISiteConfigRouteTarget is a BGP route target.
type APISiteConfigRouteTarget struct {
	// ASN is the Autonomous System Number of the route target
	ASN uint32 `json:"asn"`
	// VNI is the literal local-administrator value, nil when not set
	VNI *uint32 `json:"vni"`
	// VniSelf is true when the local-administrator value is the VPC's own L3 VNI
	VniSelf bool `json:"vniSelf"`
}

// APISiteConfigPrefixRouteTarget adds route targets to the exports of matching
// prefixes.
type APISiteConfigPrefixRouteTarget struct {
	// Prefix is the prefix to match in CIDR notation
	Prefix string `json:"prefix"`
	// MatchType is how a route's prefix is compared with Prefix
	MatchType string `json:"matchType"`
	// MaxPrefixLength is the longest matching prefix length for the Le match type, nil when not set
	MaxPrefixLength *uint32 `json:"maxPrefixLength"`
	// RouteTargets are the route targets added to a matching export
	RouteTargets []APISiteConfigRouteTarget `json:"routeTargets"`
}

// APISiteConfigVpcRoutingProfileOverrides holds the routing-profile properties
// a declared VPC sets itself. A nil property is inherited from the VPC's
// routing profile.
type APISiteConfigVpcRoutingProfileOverrides struct {
	// RouteTargetImports are the route targets imported by the DPU VRF
	RouteTargetImports *[]APISiteConfigRouteTarget `json:"routeTargetImports"`
	// RouteTargetsOnExports are the route targets applied to routes the DPU exports
	RouteTargetsOnExports *[]APISiteConfigRouteTarget `json:"routeTargetsOnExports"`
	// RouteTargetsOnExportsByPrefix are the route targets added to the exports of matching prefixes
	RouteTargetsOnExportsByPrefix *[]APISiteConfigPrefixRouteTarget `json:"routeTargetsOnExportsByPrefix"`
	// LeakDefaultRouteFromUnderlay is true when the underlay default route is imported into the Tenant VRF
	LeakDefaultRouteFromUnderlay *bool `json:"leakDefaultRouteFromUnderlay"`
	// LeakTenantHostRoutesToUnderlay is true when Tenant host routes are exported into the underlay
	LeakTenantHostRoutesToUnderlay *bool `json:"leakTenantHostRoutesToUnderlay"`
	// TenantLeakCommunitiesAccepted is true when route-leak communities sent by a host are honored
	TenantLeakCommunitiesAccepted *bool `json:"tenantLeakCommunitiesAccepted"`
	// AcceptedLeaksFromUnderlay are the prefixes allowed to leak from the underlay into the Tenant VRF
	AcceptedLeaksFromUnderlay *[]string `json:"acceptedLeaksFromUnderlay"`
	// AllowedAnycastPrefixes are the prefixes Tenant hosts may announce as anycast routes
	AllowedAnycastPrefixes *[]string `json:"allowedAnycastPrefixes"`
}

// APISiteConfigRoutingProfile holds the properties of a routing profile. A nil
// property is not set in the config, in which case Core applies its default.
type APISiteConfigRoutingProfile struct {
	// RouteTargetImports are the route targets imported by the DPU VRF
	RouteTargetImports *[]APISiteConfigRouteTarget `json:"routeTargetImports"`
	// RouteTargetsOnExports are the route targets applied to routes the DPU exports
	RouteTargetsOnExports *[]APISiteConfigRouteTarget `json:"routeTargetsOnExports"`
	// RouteTargetsOnExportsByPrefix are the route targets added to the exports of matching prefixes
	RouteTargetsOnExportsByPrefix *[]APISiteConfigPrefixRouteTarget `json:"routeTargetsOnExportsByPrefix"`
	// Internal is true for a profile of internal VPCs
	Internal *bool `json:"internal"`
	// TenantPrefixOverlapEligible is true when VPCs of the profile opt into Tenant prefix reuse checks
	TenantPrefixOverlapEligible bool `json:"tenantPrefixOverlapEligible"`
	// LeakDefaultRouteFromUnderlay is true when the underlay default route is imported into the Tenant VRF
	LeakDefaultRouteFromUnderlay *bool `json:"leakDefaultRouteFromUnderlay"`
	// LeakTenantHostRoutesToUnderlay is true when Tenant host routes are exported into the underlay
	LeakTenantHostRoutesToUnderlay *bool `json:"leakTenantHostRoutesToUnderlay"`
	// TenantLeakCommunitiesAccepted is true when route-leak communities sent by a host are honored
	TenantLeakCommunitiesAccepted *bool `json:"tenantLeakCommunitiesAccepted"`
	// AcceptedLeaksFromUnderlay are the prefixes allowed to leak from the underlay into the Tenant VRF
	AcceptedLeaksFromUnderlay *[]string `json:"acceptedLeaksFromUnderlay"`
	// AllowedAnycastPrefixes are the prefixes Tenant hosts may announce as anycast routes
	AllowedAnycastPrefixes *[]string `json:"allowedAnycastPrefixes"`
	// AccessTier controls which Tenants can use the profile, where a lower value grants broader access
	AccessTier *uint32 `json:"accessTier"`
}

// APISiteConfigNamedRoutingProfile is one named routing profile.
type APISiteConfigNamedRoutingProfile struct {
	// Name is the name of the routing profile
	Name string `json:"name"`
	APISiteConfigRoutingProfile
}

// APISiteConfigFnn holds the Fabric Nearest Neighbor (FNN) settings.
type APISiteConfigFnn struct {
	// AdminVpc holds the FNN settings of the admin network VPC, nil when not set
	AdminVpc *APISiteConfigFnnAdminVpc `json:"adminVpc"`
	// CommonInternalRouteTarget is the route target added to internal Tenant routes on export, nil when not set
	CommonInternalRouteTarget *APISiteConfigRouteTarget `json:"commonInternalRouteTarget"`
	// AdditionalRouteTargetImports are the route targets imported on DPU VRFs in addition to the per-VPC ones
	AdditionalRouteTargetImports []APISiteConfigRouteTarget `json:"additionalRouteTargetImports"`
	// RoutingProfiles are the named routing profiles
	RoutingProfiles []APISiteConfigNamedRoutingProfile `json:"routingProfiles"`
	// UseVpcVrfLoopback is true when Core allocates a loopback address for each VPC VRF
	UseVpcVrfLoopback bool `json:"useVpcVrfLoopback"`
}

// APISiteConfigFnnAdminVpc holds the FNN settings of the admin network VPC.
type APISiteConfigFnnAdminVpc struct {
	// Enabled is true when FNN applies to the admin network
	Enabled bool `json:"enabled"`
	// L3Only is true when the admin host link is routed without an L2VNI or VLAN SVI
	L3Only bool `json:"l3Only"`
	// VpcVni is the VNI of the admin network VPC, nil when not set
	VpcVni *uint32 `json:"vpcVni"`
	// RoutingProfile is the routing profile of the admin network
	RoutingProfile APISiteConfigRoutingProfile `json:"routingProfile"`
}

// APISiteConfigNetworkSecurityGroup holds the Network Security Group settings.
type APISiteConfigNetworkSecurityGroup struct {
	// MaxNetworkSecurityGroupSize is the maximum number of rules a Network Security Group expands to
	MaxNetworkSecurityGroupSize uint32 `json:"maxNetworkSecurityGroupSize"`
	// StatefulAclsEnabled is true when Network Security Groups may enable stateful egress
	StatefulAclsEnabled bool `json:"statefulAclsEnabled"`
	// PolicyOverrides are the rules applied before the rules of every Network Security Group
	PolicyOverrides []APINetworkSecurityGroupRule `json:"policyOverrides"`
}

// newAPISiteConfigRanges maps declared ranges. A nil list becomes an empty one.
func newAPISiteConfigRanges(ranges []*corev1.SiteConfigRange) []APISiteConfigRange {
	apiRanges := make([]APISiteConfigRange, 0, len(ranges))
	for _, r := range ranges {
		apiRanges = append(apiRanges, APISiteConfigRange{
			First:      r.GetFirst(),
			Last:       r.GetLast(),
			AutoAssign: r.GetAutoAssign(),
		})
	}
	return apiRanges
}

// newAPISiteConfigIbConfig maps the InfiniBand settings, nil when Core reports none.
func newAPISiteConfigIbConfig(ibConfig *corev1.SiteConfigIbConfig) *APISiteConfigIbConfig {
	if ibConfig == nil {
		return nil
	}
	return &APISiteConfigIbConfig{
		MaxPartitionPerTenant:    ibConfig.GetMaxPartitionPerTenant(),
		Enabled:                  ibConfig.GetEnabled(),
		AllowInsecure:            ibConfig.GetAllowInsecure(),
		Mtu:                      ibConfig.GetMtu(),
		RateLimit:                ibConfig.GetRateLimit(),
		ServiceLevel:             ibConfig.GetServiceLevel(),
		FabricMonitorRunInterval: ibConfig.GetFabricMonitorRunInterval().GetSeconds(),
	}
}

// newAPISiteConfigIbFabrics maps the declared InfiniBand fabrics.
func newAPISiteConfigIbFabrics(fabrics []*corev1.SiteConfigIbFabric) []APISiteConfigIbFabric {
	apiFabrics := make([]APISiteConfigIbFabric, 0, len(fabrics))
	for _, fabric := range fabrics {
		var auth *string
		if fabric.Auth != nil {
			mode := siteConfigIbFabricAuthFromProto(fabric.GetAuth())
			auth = &mode
		}
		apiFabrics = append(apiFabrics, APISiteConfigIbFabric{
			Name:       fabric.GetName(),
			Endpoints:  append([]string{}, fabric.GetEndpoints()...),
			Pkeys:      newAPISiteConfigRanges(fabric.GetPkeys()),
			Backend:    fabric.Backend,
			RemotePool: fabric.RemotePool,
			Auth:       auth,
		})
	}
	return apiFabrics
}

// newAPISiteConfigPools maps the declared resource pools.
func newAPISiteConfigPools(pools []*corev1.SiteConfigPool) []APISiteConfigPool {
	apiPools := make([]APISiteConfigPool, 0, len(pools))
	for _, pool := range pools {
		apiPools = append(apiPools, APISiteConfigPool{
			Name:              pool.GetName(),
			Type:              siteConfigPoolTypeFromProto(pool.GetType()),
			Ranges:            newAPISiteConfigRanges(pool.GetRanges()),
			Prefix:            pool.Prefix,
			DelegatePrefixLen: pool.DelegatePrefixLen,
			Backend:           pool.Backend,
			RemotePool:        pool.RemotePool,
		})
	}
	return apiPools
}

// newAPISiteConfigResourcePoolBackends maps the named resource pool backends.
func newAPISiteConfigResourcePoolBackends(backends []*corev1.SiteConfigResourcePoolBackend) []APISiteConfigResourcePoolBackend {
	apiBackends := make([]APISiteConfigResourcePoolBackend, 0, len(backends))
	for _, backend := range backends {
		var tls *APISiteConfigResourcePoolTLS
		if backend.GetTls() != nil {
			tls = &APISiteConfigResourcePoolTLS{
				CaCertFile:     backend.GetTls().CaCertFile,
				ClientCertFile: backend.GetTls().ClientCertFile,
				ClientKeyFile:  backend.GetTls().ClientKeyFile,
			}
		}
		apiBackends = append(apiBackends, APISiteConfigResourcePoolBackend{
			Name:     backend.GetName(),
			Type:     siteConfigResourcePoolBackendTypeFromProto(backend.GetType()),
			Endpoint: backend.Endpoint,
			TLS:      tls,
		})
	}
	return apiBackends
}

// newAPISiteConfigNetworks maps the declared network segments.
func newAPISiteConfigNetworks(networks []*corev1.SiteConfigNetwork) []APISiteConfigNetwork {
	apiNetworks := make([]APISiteConfigNetwork, 0, len(networks))
	for _, network := range networks {
		apiNetworks = append(apiNetworks, APISiteConfigNetwork{
			Name:                     network.GetName(),
			Type:                     siteConfigNetworkTypeFromProto(network.GetType()),
			Prefix:                   network.GetPrefix(),
			PrefixV6:                 network.PrefixV6,
			Gateway:                  network.Gateway,
			Dhcpv6LinkAddress:        network.Dhcpv6LinkAddress,
			Mtu:                      network.GetMtu(),
			ReserveFirst:             network.GetReserveFirst(),
			AllocationStrategy:       siteConfigNetworkAllocationStrategyFromProto(network.GetAllocationStrategy()),
			InferSlaacEui64Addresses: network.GetInferSlaacEui64Addresses(),
			VpcName:                  network.VpcName,
		})
	}
	return apiNetworks
}

// newAPISiteConfigVpcs maps the declared VPCs. The network virtualization
// type keeps its Core name, which is also the name the VPC endpoints use.
func newAPISiteConfigVpcs(vpcs []*corev1.SiteConfigVpc) []APISiteConfigVpc {
	apiVpcs := make([]APISiteConfigVpc, 0, len(vpcs))
	for _, vpc := range vpcs {
		var overrides *APISiteConfigVpcRoutingProfileOverrides
		if protoOverrides := vpc.GetRoutingProfileOverrides(); protoOverrides != nil {
			overrides = &APISiteConfigVpcRoutingProfileOverrides{
				RouteTargetImports:             newAPISiteConfigOptionalRouteTargets(protoOverrides.GetRouteTargetImports()),
				RouteTargetsOnExports:          newAPISiteConfigOptionalRouteTargets(protoOverrides.GetRouteTargetsOnExports()),
				RouteTargetsOnExportsByPrefix:  newAPISiteConfigOptionalPrefixRouteTargets(protoOverrides.GetRouteTargetsOnExportsByPrefix()),
				LeakDefaultRouteFromUnderlay:   protoOverrides.LeakDefaultRouteFromUnderlay,
				LeakTenantHostRoutesToUnderlay: protoOverrides.LeakTenantHostRoutesToUnderlay,
				TenantLeakCommunitiesAccepted:  protoOverrides.TenantLeakCommunitiesAccepted,
				AcceptedLeaksFromUnderlay:      newAPISiteConfigOptionalPrefixes(protoOverrides.GetAcceptedLeaksFromUnderlay()),
				AllowedAnycastPrefixes:         newAPISiteConfigOptionalPrefixes(protoOverrides.GetAllowedAnycastPrefixes()),
			}
		}
		apiVpcs = append(apiVpcs, APISiteConfigVpc{
			Name:                      vpc.GetName(),
			OrganizationID:            vpc.OrganizationId,
			NetworkVirtualizationType: vpc.GetNetworkVirtualizationType().String(),
			RoutingProfileType:        vpc.RoutingProfileType,
			RoutingProfileOverrides:   overrides,
			Vni:                       vpc.Vni,
		})
	}
	return apiVpcs
}

// newAPISiteConfigRouteTarget maps one route target.
func newAPISiteConfigRouteTarget(target *corev1.RouteTarget) APISiteConfigRouteTarget {
	return APISiteConfigRouteTarget{
		ASN:     target.GetAsn(),
		VNI:     target.Vni,
		VniSelf: target.GetVniSelf(),
	}
}

// newAPISiteConfigRouteTargets maps route targets. A nil list becomes an empty one.
func newAPISiteConfigRouteTargets(targets []*corev1.RouteTarget) []APISiteConfigRouteTarget {
	apiTargets := make([]APISiteConfigRouteTarget, 0, len(targets))
	for _, target := range targets {
		apiTargets = append(apiTargets, newAPISiteConfigRouteTarget(target))
	}
	return apiTargets
}

// newAPISiteConfigOptionalRouteTargets keeps a list that is not set apart from
// an empty one: nil when Core reports no list.
func newAPISiteConfigOptionalRouteTargets(targets *corev1.RouteTargets) *[]APISiteConfigRouteTarget {
	if targets == nil {
		return nil
	}
	apiTargets := newAPISiteConfigRouteTargets(targets.GetValues())
	return &apiTargets
}

// newAPISiteConfigOptionalPrefixRouteTargets maps per-prefix export route
// targets, nil when Core reports no list.
func newAPISiteConfigOptionalPrefixRouteTargets(entries *corev1.PrefixRouteTargets) *[]APISiteConfigPrefixRouteTarget {
	if entries == nil {
		return nil
	}
	apiEntries := make([]APISiteConfigPrefixRouteTarget, 0, len(entries.GetValues()))
	for _, entry := range entries.GetValues() {
		apiEntries = append(apiEntries, APISiteConfigPrefixRouteTarget{
			Prefix:          entry.GetPrefix(),
			MatchType:       siteConfigPrefixMatchTypeFromProto(entry.GetMatchType()),
			MaxPrefixLength: entry.MaxPrefixLength,
			RouteTargets:    newAPISiteConfigRouteTargets(entry.GetRouteTargets()),
		})
	}
	return &apiEntries
}

// newAPISiteConfigOptionalPrefixes maps a prefix list, nil when Core reports
// no list.
func newAPISiteConfigOptionalPrefixes(entries *corev1.PrefixFilterPolicyEntries) *[]string {
	if entries == nil {
		return nil
	}
	prefixes := make([]string, 0, len(entries.GetValues()))
	for _, entry := range entries.GetValues() {
		prefixes = append(prefixes, entry.GetPrefix())
	}
	return &prefixes
}

// newAPISiteConfigRoutingProfile maps the properties of a routing profile.
func newAPISiteConfigRoutingProfile(profile *corev1.NamedRoutingProfileConfig) APISiteConfigRoutingProfile {
	if profile == nil {
		return APISiteConfigRoutingProfile{}
	}
	return APISiteConfigRoutingProfile{
		RouteTargetImports:             newAPISiteConfigOptionalRouteTargets(profile.GetRouteTargetImports()),
		RouteTargetsOnExports:          newAPISiteConfigOptionalRouteTargets(profile.GetRouteTargetsOnExports()),
		RouteTargetsOnExportsByPrefix:  newAPISiteConfigOptionalPrefixRouteTargets(profile.GetRouteTargetsOnExportsByPrefix()),
		Internal:                       profile.Internal,
		TenantPrefixOverlapEligible:    profile.GetTenantPrefixOverlapEligible(),
		LeakDefaultRouteFromUnderlay:   profile.LeakDefaultRouteFromUnderlay,
		LeakTenantHostRoutesToUnderlay: profile.LeakTenantHostRoutesToUnderlay,
		TenantLeakCommunitiesAccepted:  profile.TenantLeakCommunitiesAccepted,
		AcceptedLeaksFromUnderlay:      newAPISiteConfigOptionalPrefixes(profile.GetAcceptedLeaksFromUnderlay()),
		AllowedAnycastPrefixes:         newAPISiteConfigOptionalPrefixes(profile.GetAllowedAnycastPrefixes()),
		AccessTier:                     profile.AccessTier,
	}
}

// newAPISiteConfigFnn maps the FNN settings, nil when Core reports none.
func newAPISiteConfigFnn(fnn *corev1.SiteConfigFnn) *APISiteConfigFnn {
	if fnn == nil {
		return nil
	}
	var adminVpc *APISiteConfigFnnAdminVpc
	if protoAdminVpc := fnn.GetAdminVpc(); protoAdminVpc != nil {
		adminVpc = &APISiteConfigFnnAdminVpc{
			Enabled:        protoAdminVpc.GetEnabled(),
			L3Only:         protoAdminVpc.GetL3Only(),
			VpcVni:         protoAdminVpc.VpcVni,
			RoutingProfile: newAPISiteConfigRoutingProfile(protoAdminVpc.GetRoutingProfile()),
		}
	}
	var commonInternalRouteTarget *APISiteConfigRouteTarget
	if target := fnn.GetCommonInternalRouteTarget(); target != nil {
		apiTarget := newAPISiteConfigRouteTarget(target)
		commonInternalRouteTarget = &apiTarget
	}
	routingProfiles := make([]APISiteConfigNamedRoutingProfile, 0, len(fnn.GetRoutingProfiles()))
	for _, profile := range fnn.GetRoutingProfiles() {
		routingProfiles = append(routingProfiles, APISiteConfigNamedRoutingProfile{
			Name:                        profile.GetName(),
			APISiteConfigRoutingProfile: newAPISiteConfigRoutingProfile(profile.GetConfig()),
		})
	}
	return &APISiteConfigFnn{
		AdminVpc:                     adminVpc,
		CommonInternalRouteTarget:    commonInternalRouteTarget,
		AdditionalRouteTargetImports: newAPISiteConfigRouteTargets(fnn.GetAdditionalRouteTargetImports()),
		RoutingProfiles:              routingProfiles,
		UseVpcVrfLoopback:            fnn.GetUseVpcVrfLoopback(),
	}
}

// newAPISiteConfigNetworkSecurityGroup maps the Network Security Group
// settings. Core always reports them.
func newAPISiteConfigNetworkSecurityGroup(nsg *corev1.SiteConfigNetworkSecurityGroup) APISiteConfigNetworkSecurityGroup {
	policyOverrides := make([]APINetworkSecurityGroupRule, 0, len(nsg.GetPolicyOverrides()))
	for _, attrs := range nsg.GetPolicyOverrides() {
		policyOverrides = append(policyOverrides, *NewAPINetworkSecurityGroupRule(attrs))
	}
	return APISiteConfigNetworkSecurityGroup{
		MaxNetworkSecurityGroupSize: nsg.GetMaxNetworkSecurityGroupSize(),
		StatefulAclsEnabled:         nsg.GetStatefulAclsEnabled(),
		PolicyOverrides:             policyOverrides,
	}
}

// siteConfigPoolTypeFromProto returns the REST name of a pool value type. An
// unknown value is returned under its Core name.
func siteConfigPoolTypeFromProto(poolType corev1.ResourcePoolType) string {
	switch poolType {
	case corev1.ResourcePoolType_Integer:
		return SiteConfigPoolTypeInteger
	case corev1.ResourcePoolType_Ipv4:
		return SiteConfigPoolTypeIpv4
	case corev1.ResourcePoolType_Ipv6:
		return SiteConfigPoolTypeIpv6
	case corev1.ResourcePoolType_Ipv6Prefix:
		return SiteConfigPoolTypeIpv6Prefix
	default:
		return poolType.String()
	}
}

// siteConfigResourcePoolBackendTypeFromProto returns the REST name of a
// backend allocator. An unknown value is returned under its Core name.
func siteConfigResourcePoolBackendTypeFromProto(kind corev1.ResourcePoolBackendKind) string {
	switch kind {
	case corev1.ResourcePoolBackendKind_RESOURCE_POOL_BACKEND_KIND_INTEGRATED:
		return SiteConfigResourcePoolBackendTypeIntegrated
	case corev1.ResourcePoolBackendKind_RESOURCE_POOL_BACKEND_KIND_GRPC:
		return SiteConfigResourcePoolBackendTypeGrpc
	default:
		return kind.String()
	}
}

// siteConfigIbFabricAuthFromProto returns the REST name of a UFM
// authentication method. An unknown value is returned under its Core name.
func siteConfigIbFabricAuthFromProto(mode corev1.UfmAuthMode) string {
	switch mode {
	case corev1.UfmAuthMode_UFM_AUTH_MODE_CLIENT_CERTIFICATE:
		return SiteConfigIbFabricAuthClientCertificate
	case corev1.UfmAuthMode_UFM_AUTH_MODE_TOKEN:
		return SiteConfigIbFabricAuthToken
	default:
		return mode.String()
	}
}

// siteConfigNetworkTypeFromProto returns the REST name of a network segment
// type. An unknown value is returned under its Core name.
func siteConfigNetworkTypeFromProto(segmentType corev1.NetworkSegmentType) string {
	switch segmentType {
	case corev1.NetworkSegmentType_ADMIN:
		return SiteConfigNetworkTypeAdmin
	case corev1.NetworkSegmentType_UNDERLAY:
		return SiteConfigNetworkTypeUnderlay
	case corev1.NetworkSegmentType_HOST_INBAND:
		return SiteConfigNetworkTypeHostInband
	default:
		return segmentType.String()
	}
}

// siteConfigNetworkAllocationStrategyFromProto returns the REST name of an
// address allocation strategy. An unknown value is returned under its Core name.
func siteConfigNetworkAllocationStrategyFromProto(strategy corev1.NetworkAllocationStrategy) string {
	switch strategy {
	case corev1.NetworkAllocationStrategy_NETWORK_ALLOCATION_STRATEGY_DYNAMIC:
		return SiteConfigNetworkAllocationStrategyDynamic
	case corev1.NetworkAllocationStrategy_NETWORK_ALLOCATION_STRATEGY_RESERVED:
		return SiteConfigNetworkAllocationStrategyReserved
	default:
		return strategy.String()
	}
}

// siteConfigPrefixMatchTypeFromProto returns the REST name of a prefix match
// type. An unknown value is returned under its Core name.
func siteConfigPrefixMatchTypeFromProto(matchType corev1.ExportPrefixMatchType) string {
	switch matchType {
	case corev1.ExportPrefixMatchType_EXPORT_PREFIX_MATCH_TYPE_GE:
		return SiteConfigPrefixMatchTypeGe
	case corev1.ExportPrefixMatchType_EXPORT_PREFIX_MATCH_TYPE_LE:
		return SiteConfigPrefixMatchTypeLe
	case corev1.ExportPrefixMatchType_EXPORT_PREFIX_MATCH_TYPE_EXACT:
		return SiteConfigPrefixMatchTypeExact
	default:
		return matchType.String()
	}
}
