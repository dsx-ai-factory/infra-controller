// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"math"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	"google.golang.org/protobuf/types/known/durationpb"
)

// SiteConfigVpcIsolationBehavior is the VPC isolation policy reported in Site config.
type SiteConfigVpcIsolationBehavior string

// SiteConfigDpuAgentUpgradePolicy is the DPU agent upgrade policy reported in Site config.
type SiteConfigDpuAgentUpgradePolicy string

// SiteConfigHostNamingStrategy is the Machine hostname derivation strategy reported in Site config.
type SiteConfigHostNamingStrategy string

// SiteConfigVpcPeeringPolicy is the VPC peering policy reported in Site config.
type SiteConfigVpcPeeringPolicy string

// SiteConfigComputeAllocationEnforcement is the compute Allocation enforcement mode reported in Site config.
type SiteConfigComputeAllocationEnforcement string

// SiteConfigListenMode is the transport mode of the Core gRPC API server.
type SiteConfigListenMode string

// SiteConfigBgpLeafSessionPassword is the leaf ToR BGP session password source reported in Site config.
type SiteConfigBgpLeafSessionPassword string

// SiteConfigBmcBackend is the BMC client implementation reported in Site config.
type SiteConfigBmcBackend string

// SiteConfigSelectedProfile is the default BIOS profile type reported in Site config.
type SiteConfigSelectedProfile string

// SiteConfigBmcVendor is a BMC vendor name reported in Site config.
type SiteConfigBmcVendor string

// SiteConfigBmcVendors is the list of BMC vendors reported in Site config.
type SiteConfigBmcVendors []SiteConfigBmcVendor

// SiteConfigPoolType is the value type of a declared resource pool.
type SiteConfigPoolType string

// SiteConfigResourcePoolBackendType is the allocator kind of a declared resource pool backend.
type SiteConfigResourcePoolBackendType string

// SiteConfigIbFabricAuth is the UFM authentication method of a declared InfiniBand fabric.
type SiteConfigIbFabricAuth string

// SiteConfigNetworkType is the segment type of a declared network segment.
type SiteConfigNetworkType string

// SiteConfigNetworkAllocationStrategy is the DHCP allocation strategy of a declared network segment.
type SiteConfigNetworkAllocationStrategy string

// SiteConfigPrefixMatchType is the prefix match rule of a per-prefix export route target.
type SiteConfigPrefixMatchType string

const (
	// SiteConfigVpcIsolationBehaviorMutualIsolation isolates VPCs from each other.
	SiteConfigVpcIsolationBehaviorMutualIsolation SiteConfigVpcIsolationBehavior = "MutualIsolation"
	// SiteConfigVpcIsolationBehaviorOpen applies no isolation between VPCs.
	SiteConfigVpcIsolationBehaviorOpen SiteConfigVpcIsolationBehavior = "Open"

	// SiteConfigDpuAgentUpgradePolicyOff never upgrades the DPU agent.
	SiteConfigDpuAgentUpgradePolicyOff SiteConfigDpuAgentUpgradePolicy = "Off"
	// SiteConfigDpuAgentUpgradePolicyUpOnly upgrades the DPU agent, but never downgrades it.
	SiteConfigDpuAgentUpgradePolicyUpOnly SiteConfigDpuAgentUpgradePolicy = "UpOnly"
	// SiteConfigDpuAgentUpgradePolicyUpDown upgrades or downgrades the DPU agent to match Core.
	SiteConfigDpuAgentUpgradePolicyUpDown SiteConfigDpuAgentUpgradePolicy = "UpDown"

	// SiteConfigHostNamingStrategyIPAddress derives a hostname from the Interface IP address.
	SiteConfigHostNamingStrategyIPAddress SiteConfigHostNamingStrategy = "IpAddress"
	// SiteConfigHostNamingStrategySerialNumber derives a hostname from the Machine serial number.
	SiteConfigHostNamingStrategySerialNumber SiteConfigHostNamingStrategy = "SerialNumber"
	// SiteConfigHostNamingStrategyMacAddress derives a hostname from each Interface MAC address.
	SiteConfigHostNamingStrategyMacAddress SiteConfigHostNamingStrategy = "MacAddress"
	// SiteConfigHostNamingStrategyFun assigns a stable adjective-noun hostname.
	SiteConfigHostNamingStrategyFun SiteConfigHostNamingStrategy = "Fun"

	// SiteConfigVpcPeeringPolicyExclusive allows peering only between VPCs with compatible network virtualization.
	SiteConfigVpcPeeringPolicyExclusive SiteConfigVpcPeeringPolicy = "Exclusive"
	// SiteConfigVpcPeeringPolicyMixed is a deprecated value that behaves as Exclusive.
	SiteConfigVpcPeeringPolicyMixed SiteConfigVpcPeeringPolicy = "Mixed"
	// SiteConfigVpcPeeringPolicyNone does not allow VPC peering.
	SiteConfigVpcPeeringPolicyNone SiteConfigVpcPeeringPolicy = "None"

	// SiteConfigComputeAllocationEnforcementWarnOnly never rejects an Instance request while logging what enforcement would do.
	SiteConfigComputeAllocationEnforcementWarnOnly SiteConfigComputeAllocationEnforcement = "WarnOnly"
	// SiteConfigComputeAllocationEnforcementEnforceIfPresent enforces only for a Tenant that has Allocations.
	SiteConfigComputeAllocationEnforcementEnforceIfPresent SiteConfigComputeAllocationEnforcement = "EnforceIfPresent"
	// SiteConfigComputeAllocationEnforcementAlways rejects an Instance request from a Tenant without Allocations.
	SiteConfigComputeAllocationEnforcementAlways SiteConfigComputeAllocationEnforcement = "Always"

	// SiteConfigListenModePlaintextHTTP1 serves the Core gRPC API over plaintext HTTP/1.1.
	SiteConfigListenModePlaintextHTTP1 SiteConfigListenMode = "PlaintextHttp1"
	// SiteConfigListenModePlaintextHTTP2 serves the Core gRPC API over plaintext HTTP/2.
	SiteConfigListenModePlaintextHTTP2 SiteConfigListenMode = "PlaintextHttp2"
	// SiteConfigListenModeTLS serves the Core gRPC API over TLS.
	SiteConfigListenModeTLS SiteConfigListenMode = "Tls"

	// SiteConfigBgpLeafSessionPasswordSiteWide uses one Site-wide password from the credentials store.
	SiteConfigBgpLeafSessionPasswordSiteWide SiteConfigBgpLeafSessionPassword = "SiteWide"

	// SiteConfigBmcBackendLibredfish runs BMC operations through libredfish clients.
	SiteConfigBmcBackendLibredfish SiteConfigBmcBackend = "Libredfish"
	// SiteConfigBmcBackendDrivers runs BMC operations through the drivers selected for each BMC.
	SiteConfigBmcBackendDrivers SiteConfigBmcBackend = "Drivers"

	// SiteConfigSelectedProfilePerformance applies the Performance BIOS profile.
	SiteConfigSelectedProfilePerformance SiteConfigSelectedProfile = "Performance"
	// SiteConfigSelectedProfilePowerEfficiency applies the PowerEfficiency BIOS profile.
	SiteConfigSelectedProfilePowerEfficiency SiteConfigSelectedProfile = "PowerEfficiency"

	// SiteConfigBmcVendorLenovo is the Lenovo BMC vendor.
	SiteConfigBmcVendorLenovo SiteConfigBmcVendor = "Lenovo"
	// SiteConfigBmcVendorLenovoAMI is the LenovoAMI BMC vendor.
	SiteConfigBmcVendorLenovoAMI SiteConfigBmcVendor = "LenovoAMI"
	// SiteConfigBmcVendorGigaComputing is the GigaComputing BMC vendor.
	SiteConfigBmcVendorGigaComputing SiteConfigBmcVendor = "GigaComputing"
	// SiteConfigBmcVendorDell is the Dell BMC vendor.
	SiteConfigBmcVendorDell SiteConfigBmcVendor = "Dell"
	// SiteConfigBmcVendorSupermicro is the Supermicro BMC vendor.
	SiteConfigBmcVendorSupermicro SiteConfigBmcVendor = "Supermicro"
	// SiteConfigBmcVendorHpe is the Hpe BMC vendor.
	SiteConfigBmcVendorHpe SiteConfigBmcVendor = "Hpe"
	// SiteConfigBmcVendorNvidia is the Nvidia BMC vendor.
	SiteConfigBmcVendorNvidia SiteConfigBmcVendor = "Nvidia"
	// SiteConfigBmcVendorLiteon is the Liteon BMC vendor.
	SiteConfigBmcVendorLiteon SiteConfigBmcVendor = "Liteon"
	// SiteConfigBmcVendorDelta is the Delta BMC vendor.
	SiteConfigBmcVendorDelta SiteConfigBmcVendor = "Delta"
	// SiteConfigBmcVendorSushy is the Sushy BMC vendor.
	SiteConfigBmcVendorSushy SiteConfigBmcVendor = "Sushy"
	// SiteConfigBmcVendorUnknown is a vendor name in the config that Core does not recognize.
	SiteConfigBmcVendorUnknown SiteConfigBmcVendor = "Unknown"

	// SiteConfigPoolTypeInteger is a pool of integers, such as VNIs.
	SiteConfigPoolTypeInteger SiteConfigPoolType = "Integer"
	// SiteConfigPoolTypeIpv4 is a pool of IPv4 addresses.
	SiteConfigPoolTypeIpv4 SiteConfigPoolType = "Ipv4"
	// SiteConfigPoolTypeIpv6 is a pool of IPv6 addresses.
	SiteConfigPoolTypeIpv6 SiteConfigPoolType = "Ipv6"
	// SiteConfigPoolTypeIpv6Prefix is a pool of IPv6 prefixes.
	SiteConfigPoolTypeIpv6Prefix SiteConfigPoolType = "Ipv6Prefix"

	// SiteConfigResourcePoolBackendTypeIntegrated allocates from Core's own database.
	SiteConfigResourcePoolBackendTypeIntegrated SiteConfigResourcePoolBackendType = "Integrated"
	// SiteConfigResourcePoolBackendTypeGrpc allocates through a remote gRPC service.
	SiteConfigResourcePoolBackendTypeGrpc SiteConfigResourcePoolBackendType = "Grpc"

	// SiteConfigIbFabricAuthClientCertificate authenticates to UFM with Core's client certificate.
	SiteConfigIbFabricAuthClientCertificate SiteConfigIbFabricAuth = "ClientCertificate"
	// SiteConfigIbFabricAuthToken authenticates to UFM with the stored UFM credential as a token.
	SiteConfigIbFabricAuthToken SiteConfigIbFabricAuth = "Token"

	// SiteConfigNetworkTypeAdmin is the admin network segment.
	SiteConfigNetworkTypeAdmin SiteConfigNetworkType = "Admin"
	// SiteConfigNetworkTypeUnderlay is an underlay network segment.
	SiteConfigNetworkTypeUnderlay SiteConfigNetworkType = "Underlay"
	// SiteConfigNetworkTypeHostInband is a network segment hosts reach in-band.
	SiteConfigNetworkTypeHostInband SiteConfigNetworkType = "HostInband"

	// SiteConfigNetworkAllocationStrategyDynamic hands out addresses from the segment's pool.
	SiteConfigNetworkAllocationStrategyDynamic SiteConfigNetworkAllocationStrategy = "Dynamic"
	// SiteConfigNetworkAllocationStrategyReserved serves only reserved addresses.
	SiteConfigNetworkAllocationStrategyReserved SiteConfigNetworkAllocationStrategy = "Reserved"

	// SiteConfigPrefixMatchTypeGe matches the prefix plus any more specific prefix it contains.
	SiteConfigPrefixMatchTypeGe SiteConfigPrefixMatchType = "Ge"
	// SiteConfigPrefixMatchTypeLe matches contained prefixes up to maxPrefixLength.
	SiteConfigPrefixMatchTypeLe SiteConfigPrefixMatchType = "Le"
	// SiteConfigPrefixMatchTypeExact matches only the prefix itself.
	SiteConfigPrefixMatchTypeExact SiteConfigPrefixMatchType = "Exact"
)

// APISiteConfig is the Site config of NICo Core on a Site, with secrets removed.
// It is read-only. A value changes only through the config files and a Core restart.
// It mirrors the top-level Site config keys Core reports, in camelCase. A
// duration is in whole seconds, with positive sub-second values rounded up.
type APISiteConfig struct {
	// Sitename is the human-readable name of the Site, nil when not set.
	Sitename *string `json:"sitename"`
	// Asn is the Autonomous System Number DPUs use for BGP routing.
	Asn uint32 `json:"asn"`
	// DhcpServers are the DHCP server addresses announced to DPUs.
	DhcpServers []string `json:"dhcpServers"`
	// RouteServers are the route server addresses for L2VPN support.
	RouteServers []string `json:"routeServers"`
	// EnableRouteServers reports whether route servers are added to DPU routing configs.
	EnableRouteServers bool `json:"enableRouteServers"`
	// DenyPrefixes are the prefixes Tenant Instances are blocked from reaching.
	DenyPrefixes []string `json:"denyPrefixes"`
	// SiteFabricPrefixes are the prefixes assigned for Tenant use within the Site.
	SiteFabricPrefixes []string `json:"siteFabricPrefixes"`
	// MaxSitePrefixesPerTenant is the maximum number of Tenant-managed Site prefixes kept for one Tenant.
	MaxSitePrefixesPerTenant uint32 `json:"maxSitePrefixesPerTenant"`
	// VpcIsolationBehavior is the VPC isolation policy, MutualIsolation or Open.
	VpcIsolationBehavior SiteConfigVpcIsolationBehavior `json:"vpcIsolationBehavior"`
	// InitialDomainName is the domain Core creates when none exists, nil when not set.
	InitialDomainName *string `json:"initialDomainName"`
	// InitialDpuAgentUpgradePolicy is the DPU agent upgrade policy Core stores at startup, nil when not set.
	InitialDpuAgentUpgradePolicy *SiteConfigDpuAgentUpgradePolicy `json:"initialDpuAgentUpgradePolicy"`
	// AttestationEnabled reports whether TPM-based Machine attestation is enabled.
	AttestationEnabled bool `json:"attestationEnabled"`
	// NtpServers are the NTP server addresses used for BMC time configuration and announced through DHCP.
	NtpServers []string `json:"ntpServers"`
	// Dhcpv6ServerPreference is the DHCPv6 Preference value DPU DHCP servers advertise, nil when not set.
	Dhcpv6ServerPreference *uint32 `json:"dhcpv6ServerPreference"`
	// SiteFabricNullRoutes are the blackhole route prefixes the Site config declares, nil when the key is not set.
	SiteFabricNullRoutes []string `json:"siteFabricNullRoutes"`
	// TenantPrefixOverlapEnabled reports whether Tenant prefix overlap checks are enabled.
	TenantPrefixOverlapEnabled bool `json:"tenantPrefixOverlapEnabled"`
	// MaxSitePrefixIsolationRules is the maximum compacted DPU Site prefix input admitted for a new Tenant root.
	MaxSitePrefixIsolationRules uint32 `json:"maxSitePrefixIsolationRules"`
	// CommonTenantHostAsn is the ASN Tenants use to peer with the DPU, nil when not set.
	CommonTenantHostAsn *uint32 `json:"commonTenantHostAsn"`
	// HostNamingStrategy is how new Machine hostnames are derived.
	HostNamingStrategy SiteConfigHostNamingStrategy `json:"hostNamingStrategy"`
	// VpcPeeringPolicy is the VPC peering creation policy, nil when not set.
	VpcPeeringPolicy *SiteConfigVpcPeeringPolicy `json:"vpcPeeringPolicy"`
	// VpcPeeringPolicyOnExisting is the activation policy for stored VPC peerings, nil when not set.
	VpcPeeringPolicyOnExisting *SiteConfigVpcPeeringPolicy `json:"vpcPeeringPolicyOnExisting"`
	// InternetL3Vni is the L3 VNI for FNN VPC Internet connectivity.
	InternetL3Vni uint32 `json:"internetL3Vni"`
	// DatacenterAsn is the datacenter ASN FNN uses for route targets.
	DatacenterAsn uint32 `json:"datacenterAsn"`
	// SiteGlobalVpcVni is the VNI every VRF shares, nil when not set.
	SiteGlobalVpcVni *uint32 `json:"siteGlobalVpcVni"`
	// DefaultTenantRoutingProfileType is the routing profile assigned to a Tenant when it is created.
	DefaultTenantRoutingProfileType string `json:"defaultTenantRoutingProfileType"`
	// DhcpLeaseExpiryHandling reports whether Core releases an IP address when its DHCP lease expires.
	DhcpLeaseExpiryHandling bool `json:"dhcpLeaseExpiryHandling"`
	// ComputeAllocationEnforcement is how compute Allocations are enforced on new Instance requests.
	ComputeAllocationEnforcement SiteConfigComputeAllocationEnforcement `json:"computeAllocationEnforcement"`
	// BmcRotationEnabled reports whether a Ready host rotates its BMC credentials without being forced.
	BmcRotationEnabled bool `json:"bmcRotationEnabled"`
	// UefiRotationEnabled reports whether a Ready host rotates its UEFI credentials without being forced.
	UefiRotationEnabled bool `json:"uefiRotationEnabled"`
	// NicLockdownIkmRotationEnabled reports whether SuperNIC lockdown keys migrate to a staged IKM version.
	NicLockdownIkmRotationEnabled bool `json:"nicLockdownIkmRotationEnabled"`
	// BmcFactoryResetOnInstanceTerminationEnabled reports whether Tenant release factory-resets the host BMC.
	BmcFactoryResetOnInstanceTerminationEnabled bool `json:"bmcFactoryResetOnInstanceTerminationEnabled"`
	// TpmRequired reports whether Machine registration requires a TPM module.
	TpmRequired bool `json:"tpmRequired"`
	// Listen is the socket address the Core gRPC API server listens on.
	Listen string `json:"listen"`
	// ListenOnly reports whether Core only serves connections without background services.
	ListenOnly bool `json:"listenOnly"`
	// ListenMode is the transport mode of the Core gRPC API server.
	ListenMode SiteConfigListenMode `json:"listenMode"`
	// MaxDatabaseConnections is the maximum size of the database connection pool.
	MaxDatabaseConnections uint32 `json:"maxDatabaseConnections"`
	// DatabasePoolAcquireTimeout is how long a caller may wait for a pooled database connection, in seconds.
	DatabasePoolAcquireTimeout int64 `json:"databasePoolAcquireTimeout"`
	// DatabasePoolIdleTimeout is how long a pooled database connection may sit unused, in seconds.
	DatabasePoolIdleTimeout int64 `json:"databasePoolIdleTimeout"`
	// DatabasePoolMaxLifetime is the maximum age of a pooled database connection, in seconds.
	DatabasePoolMaxLifetime int64 `json:"databasePoolMaxLifetime"`
	// DatabaseStartupRetryTimeout is how long Core retries the first database connection at startup, in seconds.
	DatabaseStartupRetryTimeout int64 `json:"databaseStartupRetryTimeout"`
	// AdminLockAdmissionPermits is the number of permits in front of the admin-segment advisory locks, nil when not set.
	AdminLockAdmissionPermits *uint32 `json:"adminLockAdmissionPermits"`
	// MaxFindByIDs is the maximum number of IDs or names one find-by-IDs style request accepts.
	MaxFindByIDs uint32 `json:"maxFindByIds"`
	// DenyUnknownFields reports whether an unknown config field prevents startup.
	DenyUnknownFields bool `json:"denyUnknownFields"`
	// InitialObjectsFile is the path of the file that seeds the database, nil when not set.
	InitialObjectsFile *string `json:"initialObjectsFile"`
	// ShutdownTimeout is how long Core waits for a graceful shutdown, in seconds.
	ShutdownTimeout int64 `json:"shutdownTimeout"`
	// EnableAdminUI reports whether Core serves the admin web UI.
	EnableAdminUI bool `json:"enableAdminUi"`
	// BypassRbac reports whether role-based access control enforcement is disabled in Core.
	BypassRbac bool `json:"bypassRbac"`
	// BgpLeafSessionPassword is the password source for leaf ToR BGP sessions, nil when not set.
	BgpLeafSessionPassword *SiteConfigBgpLeafSessionPassword `json:"bgpLeafSessionPassword"`
	// MetricsEndpoint is the socket address that serves Prometheus metrics, nil when not set.
	MetricsEndpoint *string `json:"metricsEndpoint"`
	// AltMetricPrefix is the alternative metric prefix emitted alongside the default one, nil when not set.
	AltMetricPrefix *string `json:"altMetricPrefix"`
	// PanicOnEarlyTaskReturn reports whether Core panics when a background task finishes before shutdown.
	PanicOnEarlyTaskReturn bool `json:"panicOnEarlyTaskReturn"`
	// DpuIpmiToolImpl is the IPMI tool implementation for DPU power control, nil when not set.
	DpuIpmiToolImpl *string `json:"dpuIpmiToolImpl"`
	// DpuNetworkMonitorPingerType is the pinger the DPU network monitor uses, nil when not set.
	DpuNetworkMonitorPingerType *string `json:"dpuNetworkMonitorPingerType"`
	// BmcSessionLockoutThreshold is the number of consecutive BMC login failures after which Core stops trying.
	BmcSessionLockoutThreshold uint32 `json:"bmcSessionLockoutThreshold"`
	// BmcMaxSessionsPerCaller is the maximum number of outstanding Redfish sessions per calling service on one BMC.
	BmcMaxSessionsPerCaller uint64 `json:"bmcMaxSessionsPerCaller"`
	// BmcBackend is the client BMC operations run through.
	BmcBackend SiteConfigBmcBackend `json:"bmcBackend"`
	// SSHConsoleURL is the endpoint of the SSH console service, nil when not set.
	SSHConsoleURL *string `json:"sshConsoleUrl"`
	// DpuIpmiRebootAttempts is the number of attempts per IPMI command, nil when not set.
	DpuIpmiRebootAttempts *uint32 `json:"dpuIpmiRebootAttempts"`
	// MachineUpdateRunInterval is the interval at which Core checks for Machine updates, in seconds, nil when not set.
	MachineUpdateRunInterval *int64 `json:"machineUpdateRunInterval"`
	// RetainedBootInterfaceWindow is how long a retained boot Interface pair stays applicable, in seconds, nil when not set.
	RetainedBootInterfaceWindow *int64 `json:"retainedBootInterfaceWindow"`
	// MinDpuFunctioningLinks is the minimum number of established DPU ToR BGP links, nil when not set.
	MinDpuFunctioningLinks *uint32 `json:"minDpuFunctioningLinks"`
	// AllowBmcBasicAuthFallback reports whether Core may return a user name and password for a BMC without a session service.
	AllowBmcBasicAuthFallback bool `json:"allowBmcBasicAuthFallback"`
	// AllowInsecureDiscovery reports whether Machine discovery trusts the Interface ID the caller supplies.
	AllowInsecureDiscovery bool `json:"allowInsecureDiscovery"`
	// ScoutBootInterfaceCorrectionEnabled reports whether Core may correct a recorded boot Interface selection.
	ScoutBootInterfaceCorrectionEnabled bool `json:"scoutBootInterfaceCorrectionEnabled"`
	// MaintenanceEndBootConfigRecheckEnabled is the value of the key of the same name.
	MaintenanceEndBootConfigRecheckEnabled bool `json:"maintenanceEndBootConfigRecheckEnabled"`
	// SetHTTPBootURIForVendors are the BMC vendors for which Core pins the UEFI HTTP boot URL on the BMC.
	SetHTTPBootURIForVendors SiteConfigBmcVendors `json:"setHttpBootUriForVendors"`
	// X86PxeBootURLOverride overrides the PXE boot URL on x86 Machines, nil when not set.
	X86PxeBootURLOverride *string `json:"x86PxeBootUrlOverride"`
	// ArmPxeBootURLOverride overrides the PXE boot URL on ARM Machines, nil when not set.
	ArmPxeBootURLOverride *string `json:"armPxeBootUrlOverride"`
	// PxePublicBaseURL is the base URL for Scout firmware downloads, used when NicoPxeServiceURL is nil or empty.
	PxePublicBaseURL string `json:"pxePublicBaseUrl"`
	// NicoPxeServiceURL is the PXE service URL for Scout firmware downloads and DPU DHCP configuration, nil when not set.
	NicoPxeServiceURL *string `json:"nicoPxeServiceUrl"`
	// ExternalAPIURL is the API URL handed to hosts on the static-assignments segment, nil when not set.
	ExternalAPIURL *string `json:"externalApiUrl"`
	// ExternalPxeURL is the PXE URL handed to hosts on the static-assignments segment, nil when not set.
	ExternalPxeURL *string `json:"externalPxeUrl"`
	// ExternalStaticPxeURL is the static PXE URL handed to hosts on the static-assignments segment, nil when not set.
	ExternalStaticPxeURL *string `json:"externalStaticPxeUrl"`
	// SelectedProfile is the BIOS profile type applied to a Machine without a per-model override.
	SelectedProfile SiteConfigSelectedProfile `json:"selectedProfile"`
	// IbConfig holds the InfiniBand fabric management settings, nil when the config has none.
	IbConfig *APISiteConfigIbConfig `json:"ibConfig"`
	// IbFabrics are the declared InfiniBand fabrics, sorted by name.
	IbFabrics []APISiteConfigIbFabric `json:"ibFabrics"`
	// Pools are the declared resource pools, sorted by name.
	Pools []APISiteConfigPool `json:"pools"`
	// ResourcePoolBackends are the named resource pool backends, sorted by name.
	ResourcePoolBackends []APISiteConfigResourcePoolBackend `json:"resourcePoolBackends"`
	// Networks are the network segments declared for creation at startup, sorted by name.
	Networks []APISiteConfigNetwork `json:"networks"`
	// Vpcs are the VPCs declared for creation at startup, sorted by name.
	Vpcs []APISiteConfigVpc `json:"vpcs"`
	// Fnn holds the Fabric Nearest Neighbor settings, nil when the config has none.
	Fnn *APISiteConfigFnn `json:"fnn"`
	// NetworkSecurityGroup holds the Network Security Group settings.
	NetworkSecurityGroup APISiteConfigNetworkSecurityGroup `json:"networkSecurityGroup"`
}

// NewAPISiteConfig maps the SiteConfig reported by a Site's Core onto the REST
// model. It returns nil when siteConfig is nil.
func NewAPISiteConfig(siteConfig *corev1.SiteConfig) *APISiteConfig {
	if siteConfig == nil {
		return nil
	}
	apiSiteConfig := &APISiteConfig{}
	apiSiteConfig.FromProto(siteConfig)
	return apiSiteConfig
}

// APISiteConfigRange is one declared range of pool values. Both bounds are
// part of the range.
type APISiteConfigRange struct {
	// First is the first value of the range.
	First string `json:"first"`
	// Last is the last value of the range.
	Last string `json:"last"`
	// AutoAssign is true when Core hands out values of the range on its own.
	AutoAssign bool `json:"autoAssign"`
}

// APISiteConfigIbConfig holds the InfiniBand fabric management settings.
type APISiteConfigIbConfig struct {
	// MaxPartitionPerTenant is the maximum number of InfiniBand Partitions per Tenant.
	MaxPartitionPerTenant int32 `json:"maxPartitionPerTenant"`
	// Enabled is true when Core manages InfiniBand fabrics.
	Enabled bool `json:"enabled"`
	// AllowInsecure is true when a fabric configuration that does not meet Tenant isolation requirements is accepted.
	AllowInsecure bool `json:"allowInsecure"`
	// Mtu is the maximum transmission unit of fabric traffic in KiB.
	Mtu int32 `json:"mtu"`
	// RateLimit is the rate limit of fabric traffic in Gb/s.
	RateLimit int32 `json:"rateLimit"`
	// ServiceLevel is the quality of service level of InfiniBand packets.
	ServiceLevel int32 `json:"serviceLevel"`
	// FabricMonitorRunInterval is the interval between fabric monitor runs in seconds.
	FabricMonitorRunInterval int64 `json:"fabricMonitorRunInterval"`
}

// APISiteConfigIbFabric is one declared InfiniBand fabric.
type APISiteConfigIbFabric struct {
	// Name is the name of the fabric.
	Name string `json:"name"`
	// Endpoints are the UFM endpoint addresses of the fabric.
	Endpoints []string `json:"endpoints"`
	// Pkeys are the declared PKey ranges of the fabric.
	Pkeys []APISiteConfigRange `json:"pkeys"`
	// Backend is the name of the resource pool backend that allocates the fabric's PKeys, nil when not set.
	Backend *string `json:"backend"`
	// RemotePool is the name the backend knows the PKey pool by, nil when not set.
	RemotePool *string `json:"remotePool"`
	// Auth is how Core authenticates to the fabric's UFM endpoints, nil when not set.
	Auth *SiteConfigIbFabricAuth `json:"auth"`
}

// APISiteConfigPool is one declared resource pool.
type APISiteConfigPool struct {
	// Name is the name of the pool.
	Name string `json:"name"`
	// Type is the type of the values the pool holds.
	Type SiteConfigPoolType `json:"type"`
	// Ranges are the declared value ranges of the pool.
	Ranges []APISiteConfigRange `json:"ranges"`
	// Prefix is the prefix whose addresses the pool holds, nil when the pool declares ranges.
	Prefix *string `json:"prefix"`
	// DelegatePrefixLen is the length of the prefixes an IPv6 prefix pool delegates, nil when not set.
	DelegatePrefixLen *uint32 `json:"delegatePrefixLen"`
	// Backend is the name of the resource pool backend that allocates the pool's values, nil when not set.
	Backend *string `json:"backend"`
	// RemotePool is the name the backend knows the pool by, nil when not set.
	RemotePool *string `json:"remotePool"`
}

// APISiteConfigResourcePoolBackend is one named resource pool backend.
type APISiteConfigResourcePoolBackend struct {
	// Name is the name of the backend.
	Name string `json:"name"`
	// Type is the allocator the backend uses.
	Type SiteConfigResourcePoolBackendType `json:"type"`
	// Endpoint is the origin of the remote allocator, nil for an Integrated backend.
	Endpoint *string `json:"endpoint"`
	// TLS names the TLS files for the connection to the remote allocator, nil when not set.
	TLS *APISiteConfigResourcePoolTLS `json:"tls"`
}

// APISiteConfigResourcePoolTLS names the TLS files of a resource pool backend.
// It holds file paths, never file contents.
type APISiteConfigResourcePoolTLS struct {
	// CaCertFile is the path of the CA bundle that validates the remote allocator, nil when not set.
	CaCertFile *string `json:"caCertFile"`
	// ClientCertFile is the path of the client certificate chain, nil when not set.
	ClientCertFile *string `json:"clientCertFile"`
	// ClientKeyFile is the path of the client private key, nil when not set.
	ClientKeyFile *string `json:"clientKeyFile"`
}

// APISiteConfigNetwork is one network segment declared for creation at startup.
type APISiteConfigNetwork struct {
	// Name is the name of the network segment.
	Name string `json:"name"`
	// Type is the type of the network segment.
	Type SiteConfigNetworkType `json:"type"`
	// Prefix is the prefix of the segment in CIDR notation.
	Prefix string `json:"prefix"`
	// PrefixV6 is the IPv6 prefix of a dual-stack segment, nil when not set.
	PrefixV6 *string `json:"prefixV6"`
	// Gateway is the gateway address of the prefix, nil when not set.
	Gateway *string `json:"gateway"`
	// Dhcpv6LinkAddress is the DHCPv6 relay link address that identifies the segment, nil when not set.
	Dhcpv6LinkAddress *string `json:"dhcpv6LinkAddress"`
	// Mtu is the maximum transmission unit of the segment in bytes.
	Mtu int32 `json:"mtu"`
	// ReserveFirst is the number of addresses skipped at the start of the prefix.
	ReserveFirst int32 `json:"reserveFirst"`
	// AllocationStrategy is how DHCP hands out addresses on the segment.
	AllocationStrategy SiteConfigNetworkAllocationStrategy `json:"allocationStrategy"`
	// InferSlaacEui64Addresses is true when Core infers modified EUI-64 SLAAC addresses for stateless DHCPv6 clients.
	InferSlaacEui64Addresses bool `json:"inferSlaacEui64Addresses"`
	// VpcName is the name of the declared VPC the segment is attached to, nil when not set.
	VpcName *string `json:"vpcName"`
}

// APISiteConfigVpc is one VPC declared for creation at startup.
type APISiteConfigVpc struct {
	// Name is the name of the VPC.
	Name string `json:"name"`
	// OrganizationID is the organization that owns the VPC, nil when not set.
	OrganizationID *string `json:"organizationId"`
	// NetworkVirtualizationType is the network virtualization type of the VPC.
	NetworkVirtualizationType string `json:"networkVirtualizationType"`
	// RoutingProfileType is the name of the routing profile the VPC uses, nil when not set.
	RoutingProfileType *string `json:"routingProfileType"`
	// RoutingProfileOverrides are the routing-profile properties set directly on the VPC, nil when not set.
	RoutingProfileOverrides *APISiteConfigVpcRoutingProfileOverrides `json:"routingProfileOverrides"`
	// Vni is the VNI requested for the VPC, nil when Core allocates one.
	Vni *int32 `json:"vni"`
}

// APISiteConfigRouteTarget is a BGP route target.
type APISiteConfigRouteTarget struct {
	// ASN is the Autonomous System Number of the route target.
	ASN uint32 `json:"asn"`
	// VNI is the literal local-administrator value, nil when not set.
	VNI *uint32 `json:"vni"`
	// VniSelf is true when the local-administrator value is the VPC's own L3 VNI.
	VniSelf bool `json:"vniSelf"`
}

// APISiteConfigPrefixRouteTarget adds route targets to the exports of matching
// prefixes.
type APISiteConfigPrefixRouteTarget struct {
	// Prefix is the prefix to match in CIDR notation.
	Prefix string `json:"prefix"`
	// MatchType is how a route's prefix is compared with Prefix.
	MatchType SiteConfigPrefixMatchType `json:"matchType"`
	// MaxPrefixLength is the longest matching prefix length for the Le match type, nil when not set.
	MaxPrefixLength *uint32 `json:"maxPrefixLength"`
	// RouteTargets are the route targets added to a matching export.
	RouteTargets []APISiteConfigRouteTarget `json:"routeTargets"`
}

// APISiteConfigVpcRoutingProfileOverrides holds the routing-profile properties
// a declared VPC sets itself. A nil property is inherited from the VPC's
// routing profile.
type APISiteConfigVpcRoutingProfileOverrides struct {
	// RouteTargetImports are the route targets imported by the DPU VRF.
	RouteTargetImports *[]APISiteConfigRouteTarget `json:"routeTargetImports"`
	// RouteTargetsOnExports are the route targets applied to routes the DPU exports.
	RouteTargetsOnExports *[]APISiteConfigRouteTarget `json:"routeTargetsOnExports"`
	// RouteTargetsOnExportsByPrefix are the route targets added to the exports of matching prefixes.
	RouteTargetsOnExportsByPrefix *[]APISiteConfigPrefixRouteTarget `json:"routeTargetsOnExportsByPrefix"`
	// LeakDefaultRouteFromUnderlay is true when the underlay default route is imported into the Tenant VRF.
	LeakDefaultRouteFromUnderlay *bool `json:"leakDefaultRouteFromUnderlay"`
	// LeakTenantHostRoutesToUnderlay is true when Tenant host routes are exported into the underlay.
	LeakTenantHostRoutesToUnderlay *bool `json:"leakTenantHostRoutesToUnderlay"`
	// TenantLeakCommunitiesAccepted is true when route-leak communities sent by a host are honored.
	TenantLeakCommunitiesAccepted *bool `json:"tenantLeakCommunitiesAccepted"`
	// AcceptedLeaksFromUnderlay are the prefixes allowed to leak from the underlay into the Tenant VRF.
	AcceptedLeaksFromUnderlay *[]string `json:"acceptedLeaksFromUnderlay"`
	// AllowedAnycastPrefixes are the prefixes Tenant hosts may announce as anycast routes.
	AllowedAnycastPrefixes *[]string `json:"allowedAnycastPrefixes"`
}

// APISiteConfigRoutingProfile holds the properties of a routing profile. A nil
// property is not set in the config, in which case Core applies its default.
type APISiteConfigRoutingProfile struct {
	// RouteTargetImports are the route targets imported by the DPU VRF.
	RouteTargetImports *[]APISiteConfigRouteTarget `json:"routeTargetImports"`
	// RouteTargetsOnExports are the route targets applied to routes the DPU exports.
	RouteTargetsOnExports *[]APISiteConfigRouteTarget `json:"routeTargetsOnExports"`
	// RouteTargetsOnExportsByPrefix are the route targets added to the exports of matching prefixes.
	RouteTargetsOnExportsByPrefix *[]APISiteConfigPrefixRouteTarget `json:"routeTargetsOnExportsByPrefix"`
	// Internal is true for a profile of internal VPCs.
	Internal *bool `json:"internal"`
	// TenantPrefixOverlapEligible is true when VPCs of the profile opt into Tenant prefix reuse checks.
	TenantPrefixOverlapEligible bool `json:"tenantPrefixOverlapEligible"`
	// LeakDefaultRouteFromUnderlay is true when the underlay default route is imported into the Tenant VRF.
	LeakDefaultRouteFromUnderlay *bool `json:"leakDefaultRouteFromUnderlay"`
	// LeakTenantHostRoutesToUnderlay is true when Tenant host routes are exported into the underlay.
	LeakTenantHostRoutesToUnderlay *bool `json:"leakTenantHostRoutesToUnderlay"`
	// TenantLeakCommunitiesAccepted is true when route-leak communities sent by a host are honored.
	TenantLeakCommunitiesAccepted *bool `json:"tenantLeakCommunitiesAccepted"`
	// AcceptedLeaksFromUnderlay are the prefixes allowed to leak from the underlay into the Tenant VRF.
	AcceptedLeaksFromUnderlay *[]string `json:"acceptedLeaksFromUnderlay"`
	// AllowedAnycastPrefixes are the prefixes Tenant hosts may announce as anycast routes.
	AllowedAnycastPrefixes *[]string `json:"allowedAnycastPrefixes"`
	// AccessTier controls which Tenants can use the profile, where a lower value grants broader access.
	AccessTier *uint32 `json:"accessTier"`
}

// APISiteConfigNamedRoutingProfile is one named routing profile.
type APISiteConfigNamedRoutingProfile struct {
	// Name is the name of the routing profile.
	Name string `json:"name"`
	APISiteConfigRoutingProfile
}

// APISiteConfigFnn holds the Fabric Nearest Neighbor (FNN) settings.
type APISiteConfigFnn struct {
	// AdminVpc holds the FNN settings of the admin network VPC, nil when not set.
	AdminVpc *APISiteConfigFnnAdminVpc `json:"adminVpc"`
	// CommonInternalRouteTarget is the route target added to internal Tenant routes on export, nil when not set.
	CommonInternalRouteTarget *APISiteConfigRouteTarget `json:"commonInternalRouteTarget"`
	// AdditionalRouteTargetImports are the route targets imported on DPU VRFs in addition to the per-VPC ones.
	AdditionalRouteTargetImports []APISiteConfigRouteTarget `json:"additionalRouteTargetImports"`
	// RoutingProfiles are the named routing profiles.
	RoutingProfiles []APISiteConfigNamedRoutingProfile `json:"routingProfiles"`
	// UseVpcVrfLoopback is true when Core allocates a loopback address for each VPC VRF.
	UseVpcVrfLoopback bool `json:"useVpcVrfLoopback"`
}

// APISiteConfigFnnAdminVpc holds the FNN settings of the admin network VPC.
type APISiteConfigFnnAdminVpc struct {
	// Enabled is true when FNN applies to the admin network.
	Enabled bool `json:"enabled"`
	// L3Only is true when the admin host link is routed without an L2VNI or VLAN SVI.
	L3Only bool `json:"l3Only"`
	// VpcVni is the VNI of the admin network VPC, nil when not set.
	VpcVni *uint32 `json:"vpcVni"`
	// RoutingProfile is the routing profile of the admin network.
	RoutingProfile APISiteConfigRoutingProfile `json:"routingProfile"`
}

// APISiteConfigNetworkSecurityGroup holds the Network Security Group settings.
type APISiteConfigNetworkSecurityGroup struct {
	// MaxNetworkSecurityGroupSize is the maximum number of rules a Network Security Group expands to.
	MaxNetworkSecurityGroupSize uint32 `json:"maxNetworkSecurityGroupSize"`
	// StatefulAclsEnabled is true when Network Security Groups may enable stateful egress.
	StatefulAclsEnabled bool `json:"statefulAclsEnabled"`
	// PolicyOverrides are the rules applied before the rules of every Network Security Group.
	PolicyOverrides []APINetworkSecurityGroupRule `json:"policyOverrides"`
}

// FromProto maps the SiteConfig reported by Core onto APISiteConfig. A list
// Core reports as empty stays an empty list, never null.
func (sc *APISiteConfig) FromProto(siteConfig *corev1.SiteConfig) {
	*sc = APISiteConfig{
		DhcpServers:              []string{},
		RouteServers:             []string{},
		DenyPrefixes:             []string{},
		SiteFabricPrefixes:       []string{},
		NtpServers:               []string{},
		SetHTTPBootURIForVendors: SiteConfigBmcVendors{},
		IbFabrics:                []APISiteConfigIbFabric{},
		Pools:                    []APISiteConfigPool{},
		ResourcePoolBackends:     []APISiteConfigResourcePoolBackend{},
		Networks:                 []APISiteConfigNetwork{},
		Vpcs:                     []APISiteConfigVpc{},
		NetworkSecurityGroup: APISiteConfigNetworkSecurityGroup{
			PolicyOverrides: []APINetworkSecurityGroupRule{},
		},
	}
	if siteConfig == nil {
		return
	}

	sc.Sitename = siteConfig.Sitename
	sc.Asn = siteConfig.GetAsn()
	sc.DhcpServers = append([]string{}, siteConfig.GetDhcpServers()...)
	sc.RouteServers = append([]string{}, siteConfig.GetRouteServers()...)
	sc.EnableRouteServers = siteConfig.GetEnableRouteServers()
	sc.DenyPrefixes = append([]string{}, siteConfig.GetDenyPrefixes()...)
	sc.SiteFabricPrefixes = append([]string{}, siteConfig.GetSiteFabricPrefixes()...)
	sc.MaxSitePrefixesPerTenant = siteConfig.GetMaxSitePrefixesPerTenant()
	sc.VpcIsolationBehavior.FromProto(siteConfig.GetVpcIsolationBehavior())
	sc.InitialDomainName = siteConfig.InitialDomainName

	if siteConfig.InitialDpuAgentUpgradePolicy != nil {
		var policy SiteConfigDpuAgentUpgradePolicy
		policy.FromProto(siteConfig.GetInitialDpuAgentUpgradePolicy())
		sc.InitialDpuAgentUpgradePolicy = &policy
	}

	sc.AttestationEnabled = siteConfig.GetAttestationEnabled()
	sc.NtpServers = append([]string{}, siteConfig.GetNtpServers()...)
	sc.Dhcpv6ServerPreference = siteConfig.Dhcpv6ServerPreference

	// A nil list means the config does not set the key. A declared list
	// stays a list even when it is empty.
	if siteConfig.GetSiteFabricNullRoutes() != nil {
		sc.SiteFabricNullRoutes = append([]string{}, siteConfig.GetSiteFabricNullRoutes().GetItems()...)
	}

	sc.TenantPrefixOverlapEnabled = siteConfig.GetTenantPrefixOverlapEnabled()
	sc.MaxSitePrefixIsolationRules = siteConfig.GetMaxSitePrefixIsolationRules()
	sc.CommonTenantHostAsn = siteConfig.CommonTenantHostAsn
	sc.HostNamingStrategy.FromProto(siteConfig.GetHostNamingStrategy())

	if siteConfig.VpcPeeringPolicy != nil {
		var policy SiteConfigVpcPeeringPolicy
		policy.FromProto(siteConfig.GetVpcPeeringPolicy())
		sc.VpcPeeringPolicy = &policy
	}
	if siteConfig.VpcPeeringPolicyOnExisting != nil {
		var policy SiteConfigVpcPeeringPolicy
		policy.FromProto(siteConfig.GetVpcPeeringPolicyOnExisting())
		sc.VpcPeeringPolicyOnExisting = &policy
	}

	sc.InternetL3Vni = siteConfig.GetInternetL3Vni()
	sc.DatacenterAsn = siteConfig.GetDatacenterAsn()
	sc.SiteGlobalVpcVni = siteConfig.SiteGlobalVpcVni
	sc.DefaultTenantRoutingProfileType = siteConfig.GetDefaultTenantRoutingProfileType()
	sc.DhcpLeaseExpiryHandling = siteConfig.GetDhcpLeaseExpiryHandling()
	sc.ComputeAllocationEnforcement.FromProto(siteConfig.GetComputeAllocationEnforcement())
	sc.BmcRotationEnabled = siteConfig.GetBmcRotationEnabled()
	sc.UefiRotationEnabled = siteConfig.GetUefiRotationEnabled()
	sc.NicLockdownIkmRotationEnabled = siteConfig.GetNicLockdownIkmRotationEnabled()
	sc.BmcFactoryResetOnInstanceTerminationEnabled = siteConfig.GetBmcFactoryResetOnInstanceTerminationEnabled()
	sc.TpmRequired = siteConfig.GetTpmRequired()
	sc.Listen = siteConfig.GetListen()
	sc.ListenOnly = siteConfig.GetListenOnly()
	sc.ListenMode.FromProto(siteConfig.GetListenMode())
	sc.MaxDatabaseConnections = siteConfig.GetMaxDatabaseConnections()
	sc.DatabasePoolAcquireTimeout = siteConfigDurationSeconds(siteConfig.GetDatabasePoolAcquireTimeout())
	sc.DatabasePoolIdleTimeout = siteConfigDurationSeconds(siteConfig.GetDatabasePoolIdleTimeout())
	sc.DatabasePoolMaxLifetime = siteConfigDurationSeconds(siteConfig.GetDatabasePoolMaxLifetime())
	sc.DatabaseStartupRetryTimeout = siteConfigDurationSeconds(siteConfig.GetDatabaseStartupRetryTimeout())

	if siteConfig.AdminLockAdmissionPermits != nil {
		permits := uint32(min(*siteConfig.AdminLockAdmissionPermits, uint64(math.MaxUint32)))
		sc.AdminLockAdmissionPermits = &permits
	}

	sc.MaxFindByIDs = siteConfig.GetMaxFindByIds()
	sc.DenyUnknownFields = siteConfig.GetDenyUnknownFields()
	sc.InitialObjectsFile = siteConfig.InitialObjectsFile
	sc.ShutdownTimeout = siteConfigDurationSeconds(siteConfig.GetShutdownTimeout())
	sc.EnableAdminUI = siteConfig.GetEnableAdminUi()
	sc.BypassRbac = siteConfig.GetBypassRbac()

	if siteConfig.BgpLeafSessionPassword != nil {
		var source SiteConfigBgpLeafSessionPassword
		source.FromProto(siteConfig.GetBgpLeafSessionPassword())
		sc.BgpLeafSessionPassword = &source
	}

	sc.MetricsEndpoint = siteConfig.MetricsEndpoint
	sc.AltMetricPrefix = siteConfig.AltMetricPrefix
	sc.PanicOnEarlyTaskReturn = siteConfig.GetPanicOnEarlyTaskReturn()
	sc.DpuIpmiToolImpl = siteConfig.DpuIpmiToolImpl
	sc.DpuNetworkMonitorPingerType = siteConfig.DpuNetworkMonitorPingerType
	sc.BmcSessionLockoutThreshold = siteConfig.GetBmcSessionLockoutThreshold()
	sc.BmcMaxSessionsPerCaller = siteConfig.GetBmcMaxSessionsPerCaller()
	sc.BmcBackend.FromProto(siteConfig.GetBmcBackend())
	sc.SSHConsoleURL = siteConfig.SshConsoleUrl
	sc.DpuIpmiRebootAttempts = siteConfig.DpuIpmiRebootAttempts

	if siteConfig.MachineUpdateRunInterval != nil {
		interval := int64(min(*siteConfig.MachineUpdateRunInterval, uint64(math.MaxInt64)))
		sc.MachineUpdateRunInterval = &interval
	}
	if siteConfig.RetainedBootInterfaceWindow != nil {
		seconds := siteConfigDurationSeconds(siteConfig.GetRetainedBootInterfaceWindow())
		sc.RetainedBootInterfaceWindow = &seconds
	}

	sc.MinDpuFunctioningLinks = siteConfig.MinDpuFunctioningLinks
	sc.AllowBmcBasicAuthFallback = siteConfig.GetAllowBmcBasicAuthFallback()
	sc.AllowInsecureDiscovery = siteConfig.GetAllowInsecureDiscovery()
	sc.ScoutBootInterfaceCorrectionEnabled = siteConfig.GetScoutBootInterfaceCorrectionEnabled()
	sc.MaintenanceEndBootConfigRecheckEnabled = siteConfig.GetMaintenanceEndBootConfigRecheckEnabled()
	sc.SetHTTPBootURIForVendors.FromProto(siteConfig.GetSetHttpBootUriForVendors())
	sc.X86PxeBootURLOverride = siteConfig.X86PxeBootUrlOverride
	sc.ArmPxeBootURLOverride = siteConfig.ArmPxeBootUrlOverride
	sc.PxePublicBaseURL = siteConfig.GetPxePublicBaseUrl()
	sc.NicoPxeServiceURL = siteConfig.NicoPxeServiceUrl
	sc.ExternalAPIURL = siteConfig.ExternalApiUrl
	sc.ExternalPxeURL = siteConfig.ExternalPxeUrl
	sc.ExternalStaticPxeURL = siteConfig.ExternalStaticPxeUrl
	sc.SelectedProfile.FromProto(siteConfig.GetSelectedProfile())

	protoIbConfig := siteConfig.GetIbConfig()
	if protoIbConfig != nil {
		sc.IbConfig = &APISiteConfigIbConfig{}
		sc.IbConfig.FromProto(protoIbConfig)
	}

	sc.IbFabrics = make([]APISiteConfigIbFabric, 0, len(siteConfig.GetIbFabrics()))
	for _, fabric := range siteConfig.GetIbFabrics() {
		var apiFabric APISiteConfigIbFabric
		apiFabric.FromProto(fabric)
		sc.IbFabrics = append(sc.IbFabrics, apiFabric)
	}

	sc.Pools = make([]APISiteConfigPool, 0, len(siteConfig.GetPools()))
	for _, pool := range siteConfig.GetPools() {
		var apiPool APISiteConfigPool
		apiPool.FromProto(pool)
		sc.Pools = append(sc.Pools, apiPool)
	}

	sc.ResourcePoolBackends = make([]APISiteConfigResourcePoolBackend, 0, len(siteConfig.GetResourcePoolBackends()))
	for _, backend := range siteConfig.GetResourcePoolBackends() {
		var apiBackend APISiteConfigResourcePoolBackend
		apiBackend.FromProto(backend)
		sc.ResourcePoolBackends = append(sc.ResourcePoolBackends, apiBackend)
	}

	sc.Networks = make([]APISiteConfigNetwork, 0, len(siteConfig.GetNetworks()))
	for _, network := range siteConfig.GetNetworks() {
		var apiNetwork APISiteConfigNetwork
		apiNetwork.FromProto(network)
		sc.Networks = append(sc.Networks, apiNetwork)
	}

	sc.Vpcs = make([]APISiteConfigVpc, 0, len(siteConfig.GetVpcs()))
	for _, vpc := range siteConfig.GetVpcs() {
		var apiVpc APISiteConfigVpc
		apiVpc.FromProto(vpc)
		sc.Vpcs = append(sc.Vpcs, apiVpc)
	}

	protoFnn := siteConfig.GetFnn()
	if protoFnn != nil {
		sc.Fnn = &APISiteConfigFnn{}
		sc.Fnn.FromProto(protoFnn)
	}

	sc.NetworkSecurityGroup.FromProto(siteConfig.GetNetworkSecurityGroup())
}

// siteConfigDurationSeconds converts a Core duration to whole seconds,
// rounding positive sub-second remainders up so a short non-zero timeout is
// never reported as 0.
func siteConfigDurationSeconds(d *durationpb.Duration) int64 {
	if d == nil {
		return 0
	}
	seconds := d.GetSeconds()
	if d.GetNanos() > 0 && seconds < math.MaxInt64 {
		seconds++
	}
	return seconds
}

// FromProto maps a VPC isolation policy from its Core enum value. An unknown
// value keeps its Core name so a newer Core never has its policy reported as
// another one.
func (b *SiteConfigVpcIsolationBehavior) FromProto(behavior corev1.VpcIsolationBehaviorType) {
	switch behavior {
	case corev1.VpcIsolationBehaviorType_VPC_ISOLATION_MUTUAL:
		*b = SiteConfigVpcIsolationBehaviorMutualIsolation
	case corev1.VpcIsolationBehaviorType_VPC_ISOLATION_OPEN:
		*b = SiteConfigVpcIsolationBehaviorOpen
	default:
		*b = SiteConfigVpcIsolationBehavior(behavior.String())
	}
}

// FromProto maps a DPU agent upgrade policy from its Core enum value.
func (p *SiteConfigDpuAgentUpgradePolicy) FromProto(policy corev1.AgentUpgradePolicy) {
	switch policy {
	case corev1.AgentUpgradePolicy_OFF:
		*p = SiteConfigDpuAgentUpgradePolicyOff
	case corev1.AgentUpgradePolicy_UP_ONLY:
		*p = SiteConfigDpuAgentUpgradePolicyUpOnly
	case corev1.AgentUpgradePolicy_UP_DOWN:
		*p = SiteConfigDpuAgentUpgradePolicyUpDown
	default:
		*p = SiteConfigDpuAgentUpgradePolicy(policy.String())
	}
}

// FromProto maps a Machine hostname strategy from its Core enum value.
func (s *SiteConfigHostNamingStrategy) FromProto(strategy corev1.HostNamingStrategy) {
	switch strategy {
	case corev1.HostNamingStrategy_HOST_NAMING_STRATEGY_IP_ADDRESS:
		*s = SiteConfigHostNamingStrategyIPAddress
	case corev1.HostNamingStrategy_HOST_NAMING_STRATEGY_SERIAL_NUMBER:
		*s = SiteConfigHostNamingStrategySerialNumber
	case corev1.HostNamingStrategy_HOST_NAMING_STRATEGY_MAC_ADDRESS:
		*s = SiteConfigHostNamingStrategyMacAddress
	case corev1.HostNamingStrategy_HOST_NAMING_STRATEGY_FUN:
		*s = SiteConfigHostNamingStrategyFun
	default:
		*s = SiteConfigHostNamingStrategy(strategy.String())
	}
}

// FromProto maps a VPC peering policy from its Core enum value.
func (p *SiteConfigVpcPeeringPolicy) FromProto(policy corev1.VpcPeeringPolicy) {
	switch policy {
	case corev1.VpcPeeringPolicy_VPC_PEERING_POLICY_EXCLUSIVE:
		*p = SiteConfigVpcPeeringPolicyExclusive
	case corev1.VpcPeeringPolicy_VPC_PEERING_POLICY_MIXED:
		*p = SiteConfigVpcPeeringPolicyMixed
	case corev1.VpcPeeringPolicy_VPC_PEERING_POLICY_NONE:
		*p = SiteConfigVpcPeeringPolicyNone
	default:
		*p = SiteConfigVpcPeeringPolicy(policy.String())
	}
}

// FromProto maps a compute Allocation enforcement mode from its Core enum value.
func (e *SiteConfigComputeAllocationEnforcement) FromProto(enforcement corev1.ComputeAllocationEnforcement) {
	switch enforcement {
	case corev1.ComputeAllocationEnforcement_COMPUTE_ALLOCATION_ENFORCEMENT_WARN_ONLY:
		*e = SiteConfigComputeAllocationEnforcementWarnOnly
	case corev1.ComputeAllocationEnforcement_COMPUTE_ALLOCATION_ENFORCEMENT_ENFORCE_IF_PRESENT:
		*e = SiteConfigComputeAllocationEnforcementEnforceIfPresent
	case corev1.ComputeAllocationEnforcement_COMPUTE_ALLOCATION_ENFORCEMENT_ALWAYS:
		*e = SiteConfigComputeAllocationEnforcementAlways
	default:
		*e = SiteConfigComputeAllocationEnforcement(enforcement.String())
	}
}

// FromProto maps a Core gRPC listen mode from its Core enum value.
func (m *SiteConfigListenMode) FromProto(mode corev1.ListenMode) {
	switch mode {
	case corev1.ListenMode_LISTEN_MODE_PLAINTEXT_HTTP1:
		*m = SiteConfigListenModePlaintextHTTP1
	case corev1.ListenMode_LISTEN_MODE_PLAINTEXT_HTTP2:
		*m = SiteConfigListenModePlaintextHTTP2
	case corev1.ListenMode_LISTEN_MODE_TLS:
		*m = SiteConfigListenModeTLS
	default:
		*m = SiteConfigListenMode(mode.String())
	}
}

// FromProto maps a leaf ToR BGP session password source from its Core enum value.
func (s *SiteConfigBgpLeafSessionPassword) FromProto(source corev1.BgpLeafSessionPassword) {
	switch source {
	case corev1.BgpLeafSessionPassword_BGP_LEAF_SESSION_PASSWORD_SITE_WIDE:
		*s = SiteConfigBgpLeafSessionPasswordSiteWide
	default:
		*s = SiteConfigBgpLeafSessionPassword(source.String())
	}
}

// FromProto maps a BMC client backend from its Core enum value.
func (b *SiteConfigBmcBackend) FromProto(backend corev1.BmcBackend) {
	switch backend {
	case corev1.BmcBackend_BMC_BACKEND_LIBREDFISH:
		*b = SiteConfigBmcBackendLibredfish
	case corev1.BmcBackend_BMC_BACKEND_DRIVERS:
		*b = SiteConfigBmcBackendDrivers
	default:
		*b = SiteConfigBmcBackend(backend.String())
	}
}

// FromProto maps BMC vendors from their Core enum values. The list is empty,
// never nil, when there are none.
func (v *SiteConfigBmcVendors) FromProto(vendors []corev1.BmcVendor) {
	names := make(SiteConfigBmcVendors, 0, len(vendors))
	for _, vendor := range vendors {
		var name SiteConfigBmcVendor
		name.FromProto(vendor)
		names = append(names, name)
	}
	*v = names
}

// FromProto maps a BMC vendor from its Core enum value.
func (v *SiteConfigBmcVendor) FromProto(vendor corev1.BmcVendor) {
	switch vendor {
	case corev1.BmcVendor_BMC_VENDOR_LENOVO:
		*v = SiteConfigBmcVendorLenovo
	case corev1.BmcVendor_BMC_VENDOR_LENOVO_AMI:
		*v = SiteConfigBmcVendorLenovoAMI
	case corev1.BmcVendor_BMC_VENDOR_GIGA_COMPUTING:
		*v = SiteConfigBmcVendorGigaComputing
	case corev1.BmcVendor_BMC_VENDOR_DELL:
		*v = SiteConfigBmcVendorDell
	case corev1.BmcVendor_BMC_VENDOR_SUPERMICRO:
		*v = SiteConfigBmcVendorSupermicro
	case corev1.BmcVendor_BMC_VENDOR_HPE:
		*v = SiteConfigBmcVendorHpe
	case corev1.BmcVendor_BMC_VENDOR_NVIDIA:
		*v = SiteConfigBmcVendorNvidia
	case corev1.BmcVendor_BMC_VENDOR_LITEON:
		*v = SiteConfigBmcVendorLiteon
	case corev1.BmcVendor_BMC_VENDOR_DELTA:
		*v = SiteConfigBmcVendorDelta
	case corev1.BmcVendor_BMC_VENDOR_SUSHY:
		*v = SiteConfigBmcVendorSushy
	case corev1.BmcVendor_BMC_VENDOR_UNKNOWN:
		*v = SiteConfigBmcVendorUnknown
	default:
		*v = SiteConfigBmcVendor(vendor.String())
	}
}

// FromProto maps a BIOS profile type from its Core enum value.
func (p *SiteConfigSelectedProfile) FromProto(profile corev1.BiosProfileType) {
	switch profile {
	case corev1.BiosProfileType_BIOS_PROFILE_TYPE_PERFORMANCE:
		*p = SiteConfigSelectedProfilePerformance
	case corev1.BiosProfileType_BIOS_PROFILE_TYPE_POWER_EFFICIENCY:
		*p = SiteConfigSelectedProfilePowerEfficiency
	default:
		*p = SiteConfigSelectedProfile(profile.String())
	}
}

// FromProto maps a resource pool value type from its Core enum value.
func (t *SiteConfigPoolType) FromProto(poolType corev1.ResourcePoolType) {
	switch poolType {
	case corev1.ResourcePoolType_Integer:
		*t = SiteConfigPoolTypeInteger
	case corev1.ResourcePoolType_Ipv4:
		*t = SiteConfigPoolTypeIpv4
	case corev1.ResourcePoolType_Ipv6:
		*t = SiteConfigPoolTypeIpv6
	case corev1.ResourcePoolType_Ipv6Prefix:
		*t = SiteConfigPoolTypeIpv6Prefix
	default:
		*t = SiteConfigPoolType(poolType.String())
	}
}

// FromProto maps a resource pool backend allocator kind from its Core enum value.
func (t *SiteConfigResourcePoolBackendType) FromProto(kind corev1.ResourcePoolBackendKind) {
	switch kind {
	case corev1.ResourcePoolBackendKind_RESOURCE_POOL_BACKEND_KIND_INTEGRATED:
		*t = SiteConfigResourcePoolBackendTypeIntegrated
	case corev1.ResourcePoolBackendKind_RESOURCE_POOL_BACKEND_KIND_GRPC:
		*t = SiteConfigResourcePoolBackendTypeGrpc
	default:
		*t = SiteConfigResourcePoolBackendType(kind.String())
	}
}

// FromProto maps a UFM authentication method from its Core enum value.
func (a *SiteConfigIbFabricAuth) FromProto(mode corev1.UfmAuthMode) {
	switch mode {
	case corev1.UfmAuthMode_UFM_AUTH_MODE_CLIENT_CERTIFICATE:
		*a = SiteConfigIbFabricAuthClientCertificate
	case corev1.UfmAuthMode_UFM_AUTH_MODE_TOKEN:
		*a = SiteConfigIbFabricAuthToken
	default:
		*a = SiteConfigIbFabricAuth(mode.String())
	}
}

// FromProto maps a network segment type from its Core enum value.
func (t *SiteConfigNetworkType) FromProto(segmentType corev1.NetworkSegmentType) {
	switch segmentType {
	case corev1.NetworkSegmentType_ADMIN:
		*t = SiteConfigNetworkTypeAdmin
	case corev1.NetworkSegmentType_UNDERLAY:
		*t = SiteConfigNetworkTypeUnderlay
	case corev1.NetworkSegmentType_HOST_INBAND:
		*t = SiteConfigNetworkTypeHostInband
	default:
		*t = SiteConfigNetworkType(segmentType.String())
	}
}

// FromProto maps a network allocation strategy from its Core enum value.
func (s *SiteConfigNetworkAllocationStrategy) FromProto(strategy corev1.NetworkAllocationStrategy) {
	switch strategy {
	case corev1.NetworkAllocationStrategy_NETWORK_ALLOCATION_STRATEGY_DYNAMIC:
		*s = SiteConfigNetworkAllocationStrategyDynamic
	case corev1.NetworkAllocationStrategy_NETWORK_ALLOCATION_STRATEGY_RESERVED:
		*s = SiteConfigNetworkAllocationStrategyReserved
	default:
		*s = SiteConfigNetworkAllocationStrategy(strategy.String())
	}
}

// FromProto maps a prefix match type from its Core enum value.
func (m *SiteConfigPrefixMatchType) FromProto(matchType corev1.ExportPrefixMatchType) {
	switch matchType {
	case corev1.ExportPrefixMatchType_EXPORT_PREFIX_MATCH_TYPE_GE:
		*m = SiteConfigPrefixMatchTypeGe
	case corev1.ExportPrefixMatchType_EXPORT_PREFIX_MATCH_TYPE_LE:
		*m = SiteConfigPrefixMatchTypeLe
	case corev1.ExportPrefixMatchType_EXPORT_PREFIX_MATCH_TYPE_EXACT:
		*m = SiteConfigPrefixMatchTypeExact
	default:
		*m = SiteConfigPrefixMatchType(matchType.String())
	}
}

// FromProto maps one declared value range.
func (r *APISiteConfigRange) FromProto(p *corev1.SiteConfigRange) {
	*r = APISiteConfigRange{}
	if p == nil {
		return
	}
	r.First = p.GetFirst()
	r.Last = p.GetLast()
	r.AutoAssign = p.GetAutoAssign()
}

func siteConfigRangesFromProto(ranges []*corev1.SiteConfigRange) []APISiteConfigRange {
	apiRanges := make([]APISiteConfigRange, 0, len(ranges))
	for _, r := range ranges {
		var apiRange APISiteConfigRange
		apiRange.FromProto(r)
		apiRanges = append(apiRanges, apiRange)
	}
	return apiRanges
}

// FromProto maps the InfiniBand fabric management settings.
func (ib *APISiteConfigIbConfig) FromProto(p *corev1.SiteConfigIbConfig) {
	*ib = APISiteConfigIbConfig{}
	if p == nil {
		return
	}
	ib.MaxPartitionPerTenant = p.GetMaxPartitionPerTenant()
	ib.Enabled = p.GetEnabled()
	ib.AllowInsecure = p.GetAllowInsecure()
	ib.Mtu = p.GetMtu()
	ib.RateLimit = p.GetRateLimit()
	ib.ServiceLevel = p.GetServiceLevel()
	ib.FabricMonitorRunInterval = siteConfigDurationSeconds(p.GetFabricMonitorRunInterval())
}

// FromProto maps one declared InfiniBand fabric.
func (f *APISiteConfigIbFabric) FromProto(p *corev1.SiteConfigIbFabric) {
	*f = APISiteConfigIbFabric{
		Endpoints: []string{},
		Pkeys:     []APISiteConfigRange{},
	}
	if p == nil {
		return
	}
	f.Name = p.GetName()
	f.Endpoints = append([]string{}, p.GetEndpoints()...)
	f.Pkeys = siteConfigRangesFromProto(p.GetPkeys())
	f.Backend = p.Backend
	f.RemotePool = p.RemotePool
	if p.Auth != nil {
		var mode SiteConfigIbFabricAuth
		mode.FromProto(p.GetAuth())
		f.Auth = &mode
	}
}

// FromProto maps one declared resource pool.
func (pool *APISiteConfigPool) FromProto(p *corev1.SiteConfigPool) {
	*pool = APISiteConfigPool{
		Ranges: []APISiteConfigRange{},
	}
	if p == nil {
		return
	}
	pool.Name = p.GetName()
	pool.Type.FromProto(p.GetType())
	pool.Ranges = siteConfigRangesFromProto(p.GetRanges())
	pool.Prefix = p.Prefix
	pool.DelegatePrefixLen = p.DelegatePrefixLen
	pool.Backend = p.Backend
	pool.RemotePool = p.RemotePool
}

// FromProto maps TLS file paths for a remote resource pool backend.
func (tls *APISiteConfigResourcePoolTLS) FromProto(p *corev1.SiteConfigResourcePoolTls) {
	*tls = APISiteConfigResourcePoolTLS{}
	if p == nil {
		return
	}
	tls.CaCertFile = p.CaCertFile
	tls.ClientCertFile = p.ClientCertFile
	tls.ClientKeyFile = p.ClientKeyFile
}

// FromProto maps one named resource pool backend.
func (b *APISiteConfigResourcePoolBackend) FromProto(p *corev1.SiteConfigResourcePoolBackend) {
	*b = APISiteConfigResourcePoolBackend{}
	if p == nil {
		return
	}
	b.Name = p.GetName()
	b.Type.FromProto(p.GetType())
	b.Endpoint = p.Endpoint
	protoTLS := p.GetTls()
	if protoTLS != nil {
		b.TLS = &APISiteConfigResourcePoolTLS{}
		b.TLS.FromProto(protoTLS)
	}
}

// FromProto maps one declared network segment.
func (n *APISiteConfigNetwork) FromProto(p *corev1.SiteConfigNetwork) {
	*n = APISiteConfigNetwork{}
	if p == nil {
		return
	}
	n.Name = p.GetName()
	n.Type.FromProto(p.GetType())
	n.Prefix = p.GetPrefix()
	n.PrefixV6 = p.PrefixV6
	n.Gateway = p.Gateway
	n.Dhcpv6LinkAddress = p.Dhcpv6LinkAddress
	n.Mtu = p.GetMtu()
	n.ReserveFirst = p.GetReserveFirst()
	n.AllocationStrategy.FromProto(p.GetAllocationStrategy())
	n.InferSlaacEui64Addresses = p.GetInferSlaacEui64Addresses()
	n.VpcName = p.VpcName
}

// FromProto maps one declared VPC. The network virtualization type keeps its
// Core name, which is also the name the VPC endpoints use.
func (v *APISiteConfigVpc) FromProto(p *corev1.SiteConfigVpc) {
	*v = APISiteConfigVpc{}
	if p == nil {
		return
	}
	v.Name = p.GetName()
	v.OrganizationID = p.OrganizationId
	v.NetworkVirtualizationType = p.GetNetworkVirtualizationType().String()
	v.RoutingProfileType = p.RoutingProfileType
	protoOverrides := p.GetRoutingProfileOverrides()
	if protoOverrides != nil {
		v.RoutingProfileOverrides = &APISiteConfigVpcRoutingProfileOverrides{}
		v.RoutingProfileOverrides.FromProto(protoOverrides)
	}
	v.Vni = p.Vni
}

// FromProto maps one BGP route target.
func (rt *APISiteConfigRouteTarget) FromProto(p *corev1.RouteTarget) {
	*rt = APISiteConfigRouteTarget{}
	if p == nil {
		return
	}
	rt.ASN = p.GetAsn()
	rt.VNI = p.Vni
	rt.VniSelf = p.GetVniSelf()
}

func siteConfigRouteTargetsFromProto(targets []*corev1.RouteTarget) []APISiteConfigRouteTarget {
	apiTargets := make([]APISiteConfigRouteTarget, 0, len(targets))
	for _, target := range targets {
		var apiTarget APISiteConfigRouteTarget
		apiTarget.FromProto(target)
		apiTargets = append(apiTargets, apiTarget)
	}
	return apiTargets
}

func siteConfigOptionalRouteTargetsFromProto(targets *corev1.RouteTargets) *[]APISiteConfigRouteTarget {
	if targets == nil {
		return nil
	}
	apiTargets := siteConfigRouteTargetsFromProto(targets.GetValues())
	return &apiTargets
}

// FromProto maps one per-prefix export route target entry.
func (prt *APISiteConfigPrefixRouteTarget) FromProto(p *corev1.PrefixRouteTarget) {
	*prt = APISiteConfigPrefixRouteTarget{
		RouteTargets: []APISiteConfigRouteTarget{},
	}
	if p == nil {
		return
	}
	prt.Prefix = p.GetPrefix()
	prt.MatchType.FromProto(p.GetMatchType())
	prt.MaxPrefixLength = p.MaxPrefixLength
	prt.RouteTargets = siteConfigRouteTargetsFromProto(p.GetRouteTargets())
}

func siteConfigOptionalPrefixRouteTargetsFromProto(entries *corev1.PrefixRouteTargets) *[]APISiteConfigPrefixRouteTarget {
	if entries == nil {
		return nil
	}
	apiEntries := make([]APISiteConfigPrefixRouteTarget, 0, len(entries.GetValues()))
	for _, entry := range entries.GetValues() {
		var apiEntry APISiteConfigPrefixRouteTarget
		apiEntry.FromProto(entry)
		apiEntries = append(apiEntries, apiEntry)
	}
	return &apiEntries
}

func siteConfigOptionalPrefixesFromProto(entries *corev1.PrefixFilterPolicyEntries) *[]string {
	if entries == nil {
		return nil
	}
	prefixes := make([]string, 0, len(entries.GetValues()))
	for _, entry := range entries.GetValues() {
		prefixes = append(prefixes, entry.GetPrefix())
	}
	return &prefixes
}

// FromProto maps routing-profile overrides declared directly on a VPC.
func (o *APISiteConfigVpcRoutingProfileOverrides) FromProto(p *corev1.VpcRoutingProfileOverrides) {
	*o = APISiteConfigVpcRoutingProfileOverrides{}
	if p == nil {
		return
	}
	o.RouteTargetImports = siteConfigOptionalRouteTargetsFromProto(p.GetRouteTargetImports())
	o.RouteTargetsOnExports = siteConfigOptionalRouteTargetsFromProto(p.GetRouteTargetsOnExports())
	o.RouteTargetsOnExportsByPrefix = siteConfigOptionalPrefixRouteTargetsFromProto(p.GetRouteTargetsOnExportsByPrefix())
	o.LeakDefaultRouteFromUnderlay = p.LeakDefaultRouteFromUnderlay
	o.LeakTenantHostRoutesToUnderlay = p.LeakTenantHostRoutesToUnderlay
	o.TenantLeakCommunitiesAccepted = p.TenantLeakCommunitiesAccepted
	o.AcceptedLeaksFromUnderlay = siteConfigOptionalPrefixesFromProto(p.GetAcceptedLeaksFromUnderlay())
	o.AllowedAnycastPrefixes = siteConfigOptionalPrefixesFromProto(p.GetAllowedAnycastPrefixes())
}

// FromProto maps the properties of a routing profile.
func (rp *APISiteConfigRoutingProfile) FromProto(p *corev1.NamedRoutingProfileConfig) {
	*rp = APISiteConfigRoutingProfile{}
	if p == nil {
		return
	}
	rp.RouteTargetImports = siteConfigOptionalRouteTargetsFromProto(p.GetRouteTargetImports())
	rp.RouteTargetsOnExports = siteConfigOptionalRouteTargetsFromProto(p.GetRouteTargetsOnExports())
	rp.RouteTargetsOnExportsByPrefix = siteConfigOptionalPrefixRouteTargetsFromProto(p.GetRouteTargetsOnExportsByPrefix())
	rp.Internal = p.Internal
	rp.TenantPrefixOverlapEligible = p.GetTenantPrefixOverlapEligible()
	rp.LeakDefaultRouteFromUnderlay = p.LeakDefaultRouteFromUnderlay
	rp.LeakTenantHostRoutesToUnderlay = p.LeakTenantHostRoutesToUnderlay
	rp.TenantLeakCommunitiesAccepted = p.TenantLeakCommunitiesAccepted
	rp.AcceptedLeaksFromUnderlay = siteConfigOptionalPrefixesFromProto(p.GetAcceptedLeaksFromUnderlay())
	rp.AllowedAnycastPrefixes = siteConfigOptionalPrefixesFromProto(p.GetAllowedAnycastPrefixes())
	rp.AccessTier = p.AccessTier
}

// FromProto maps one named routing profile.
func (nrp *APISiteConfigNamedRoutingProfile) FromProto(p *corev1.NamedRoutingProfile) {
	*nrp = APISiteConfigNamedRoutingProfile{}
	if p == nil {
		return
	}
	nrp.Name = p.GetName()
	nrp.APISiteConfigRoutingProfile.FromProto(p.GetConfig())
}

// FromProto maps the FNN settings of the admin network VPC.
func (a *APISiteConfigFnnAdminVpc) FromProto(p *corev1.SiteConfigFnnAdminVpc) {
	*a = APISiteConfigFnnAdminVpc{}
	if p == nil {
		return
	}
	a.Enabled = p.GetEnabled()
	a.L3Only = p.GetL3Only()
	a.VpcVni = p.VpcVni
	a.RoutingProfile.FromProto(p.GetRoutingProfile())
}

// FromProto maps the FNN settings.
func (fnn *APISiteConfigFnn) FromProto(p *corev1.SiteConfigFnn) {
	*fnn = APISiteConfigFnn{
		AdditionalRouteTargetImports: []APISiteConfigRouteTarget{},
		RoutingProfiles:              []APISiteConfigNamedRoutingProfile{},
	}
	if p == nil {
		return
	}
	protoAdminVpc := p.GetAdminVpc()
	if protoAdminVpc != nil {
		fnn.AdminVpc = &APISiteConfigFnnAdminVpc{}
		fnn.AdminVpc.FromProto(protoAdminVpc)
	}
	target := p.GetCommonInternalRouteTarget()
	if target != nil {
		var apiTarget APISiteConfigRouteTarget
		apiTarget.FromProto(target)
		fnn.CommonInternalRouteTarget = &apiTarget
	}
	fnn.AdditionalRouteTargetImports = siteConfigRouteTargetsFromProto(p.GetAdditionalRouteTargetImports())
	fnn.RoutingProfiles = make([]APISiteConfigNamedRoutingProfile, 0, len(p.GetRoutingProfiles()))
	for _, profile := range p.GetRoutingProfiles() {
		var apiProfile APISiteConfigNamedRoutingProfile
		apiProfile.FromProto(profile)
		fnn.RoutingProfiles = append(fnn.RoutingProfiles, apiProfile)
	}
	fnn.UseVpcVrfLoopback = p.GetUseVpcVrfLoopback()
}

// FromProto maps the Network Security Group settings, skipping nil rule entries.
func (nsg *APISiteConfigNetworkSecurityGroup) FromProto(p *corev1.SiteConfigNetworkSecurityGroup) {
	*nsg = APISiteConfigNetworkSecurityGroup{
		PolicyOverrides: []APINetworkSecurityGroupRule{},
	}
	if p == nil {
		return
	}
	nsg.MaxNetworkSecurityGroupSize = p.GetMaxNetworkSecurityGroupSize()
	nsg.StatefulAclsEnabled = p.GetStatefulAclsEnabled()
	nsg.PolicyOverrides = make([]APINetworkSecurityGroupRule, 0, len(p.GetPolicyOverrides()))
	for _, attrs := range p.GetPolicyOverrides() {
		if attrs == nil {
			continue
		}
		var rule APINetworkSecurityGroupRule
		rule.FromProto(attrs)
		nsg.PolicyOverrides = append(nsg.PolicyOverrides, rule)
	}
}

