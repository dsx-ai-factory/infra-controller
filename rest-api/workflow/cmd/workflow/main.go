// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"context"
	"fmt"
	"net/http"
	"os"
	"time"

	"github.com/getsentry/sentry-go"
	sentryZerolog "github.com/getsentry/sentry-go/zerolog"
	"github.com/rs/zerolog"
	"github.com/rs/zerolog/log"
	zlogadapter "logur.dev/adapter/zerolog"
	"logur.dev/logur"

	tsdkClient "go.temporal.io/sdk/client"
	tsdkWorker "go.temporal.io/sdk/worker"

	"github.com/prometheus/client_golang/prometheus"
	"github.com/prometheus/client_golang/prometheus/collectors"
	"github.com/prometheus/client_golang/prometheus/promhttp"

	cotel "github.com/NVIDIA/infra-controller/rest-api/common/pkg/otel"
	ctemporal "github.com/NVIDIA/infra-controller/rest-api/common/pkg/temporal"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	csm "github.com/NVIDIA/infra-controller/rest-api/site-manager/pkg/sites"

	"github.com/NVIDIA/infra-controller/rest-api/workflow/internal/config"

	cwm "github.com/NVIDIA/infra-controller/rest-api/workflow/internal/metrics"
	cwfh "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/health"
	cwfn "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/namespace"

	sc "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/client/site"

	machineActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/machine"
	machineWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/machine"

	vpcActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/vpc"
	vpcWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/vpc"

	subnetActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/subnet"
	subnetWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/subnet"

	instanceActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/instance"
	instanceWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/instance"

	userActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/user"
	userWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/user"

	siteActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/site"
	siteWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/site"

	sshKeyGroupActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/sshkeygroup"
	sshKeyGroupWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/sshkeygroup"

	ibpActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/infinibandpartition"
	sxpActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/spectrumxpartition"
	ibpWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/infinibandpartition"
	sxpWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/spectrumxpartition"

	dhcpOptionSetActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/dhcpoptionset"
	dhcpOptionSetWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/dhcpoptionset"

	expectedMachineActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/expectedmachine"
	expectedMachineWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/expectedmachine"

	expectedPowerShelfActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/expectedpowershelf"
	expectedPowerShelfWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/expectedpowershelf"

	expectedRackActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/expectedrack"
	expectedRackGroupActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/expectedrackgroup"
	expectedRackWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/expectedrack"
	expectedRackGroupWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/expectedrackgroup"

	expectedSwitchActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/expectedswitch"
	expectedSwitchWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/expectedswitch"

	tenantActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/tenant"
	tenantWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/tenant"

	instanceTypeActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/instancetype"
	instanceTypeWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/instancetype"

	networkSecurityGroupActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/networksecuritygroup"
	networkSecurityGroupWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/networksecuritygroup"

	osImageActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/operatingsystem"
	osImageWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/operatingsystem"

	ipxeTemplateActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/ipxetemplate"
	ipxeTemplateWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/ipxetemplate"

	skuActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/sku"
	skuWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/sku"

	sitePrefixActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/siteprefix"
	vpcPrefixActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/vpcprefix"
	sitePrefixWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/siteprefix"
	vpcPrefixWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/vpcprefix"

	vpcPeeringActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/vpcpeering"
	vpcPeeringWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/vpcpeering"

	dpuExtensionServiceActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/dpuextensionservice"
	dpuExtensionServiceWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/dpuextensionservice"

	nvLinkLogicalPartitionActivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/nvlinklogicalpartition"
	nvLinkLogicalPartitionWorkflow "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/workflow/nvlinklogicalpartition"
)

const (
	// ZerologMessageFieldName specifies the field name for log message
	ZerologMessageFieldName = "msg"
	// ZerologLevelFieldName specifies the field name for log level
	ZerologLevelFieldName = "type"
)

func main() {
	// Initialize logger
	zerolog.TimeFieldFormat = zerolog.TimeFormatUnix
	zerolog.LevelFieldName = ZerologLevelFieldName
	zerolog.MessageFieldName = ZerologMessageFieldName

	if err := run(context.Background()); err != nil {
		log.Error().Err(err).Msg("workflow worker stopped with an error")
		os.Exit(1)
	}
}

func run(ctx context.Context) error {
	cfg := config.NewConfig()
	defer cfg.Close()

	otelShutdown, err := cotel.Bootstrap(ctx, cfg.GetTracingEnabled(), cfg.GetTracingServiceName())
	if err != nil {
		return fmt.Errorf("failed to initialize tracing: %w", err)
	}

	defer func() {
		shutdownCtx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		if err := otelShutdown(shutdownCtx); err != nil {
			log.Error().Err(err).Msg("failed to shut down tracing")
		}
	}()

	dbConfig := cfg.GetDBConfig()

	// Initialize DB connection
	dbSession, err := cdb.NewSession(ctx, dbConfig.Host, dbConfig.Port, dbConfig.Name, dbConfig.User, dbConfig.Password, "")
	if err != nil {
		return fmt.Errorf("failed to initialize DB session: %w", err)
	}
	defer dbSession.Close()

	// Initializer Temporal client
	// Create the client object just once per process
	log.Info().Msg("creating Temporal client")

	// set up sentry client
	sentryDSN := os.Getenv("SENTRY_DSN")
	if sentryDSN != "" {
		// Initialize Sentry
		err := sentry.Init(sentry.ClientOptions{
			Dsn: sentryDSN,
			BeforeSend: func(event *sentry.Event, hint *sentry.EventHint) *sentry.Event {
				// Modify or filter events before sending them to Sentry
				return event
			},
			Debug:            true,
			AttachStacktrace: true,
		})
		if err != nil {
			log.Error().Err(err).Msg("Sentry initialization failed")
		} else {
			defer sentry.Flush(2 * time.Second)

			// Configure Zerolog to use Sentry as a writer
			sentryWriter, err := sentryZerolog.New(sentryZerolog.Config{
				ClientOptions: sentry.ClientOptions{
					Dsn: sentryDSN,
				},
				Options: sentryZerolog.Options{
					Levels:          []zerolog.Level{zerolog.ErrorLevel, zerolog.FatalLevel, zerolog.PanicLevel},
					WithBreadcrumbs: true,
					FlushTimeout:    3 * time.Second,
				},
			})
			if err != nil {
				log.Error().Err(err).Msg("failed to create Sentry writer")
			} else {
				defer sentryWriter.Close()

				// Use Sentry writer in Zerolog
				log.Logger = zerolog.New(zerolog.MultiLevelWriter(os.Stderr, sentryWriter))
			}
		}
	}

	tLogger := logur.LoggerToKV(zlogadapter.New(zerolog.New(os.Stderr)))
	var tc tsdkClient.Client

	tcfg, err := cfg.GetTemporalConfig()
	if err != nil {
		return fmt.Errorf("failed to get Temporal config: %w", err)
	}

	// Both workers run this binary, but only the cloud one calls Site Manager,
	// so only it is given an identity to present. Configured here rather than
	// at startup because which worker this is only becomes known once the
	// Temporal namespace is read.
	if tcfg.Namespace == cwfn.CloudNamespace && cfg.GetSiteManagerEndpoint() != "" {
		// Site Manager authorizes its callers by the SPIFFE identity in their
		// client certificate, so the identity is configured before anything
		// calls it.
		releaseSiteManager, serr := csm.ConfigureClient(cfg.GetSiteManagerClientOptions())
		if serr != nil {
			return fmt.Errorf("failed to configure the Site Manager client: %w", serr)
		}
		defer releaseSiteManager()
	}

	// Shared options carry the payload converter every binary agrees on and,
	// when transport tracing is configured, the OpenTelemetry interceptor.
	// The SDK applies a client interceptor that also implements the worker
	// interface to every worker built from that client, so the worker must
	// not register it again.
	tOptions, err := ctemporal.ClientOptions(tcfg.GetHostPort(), tcfg.Namespace, tcfg.ClientTLSCfg, tLogger)
	if err != nil {
		return fmt.Errorf("failed to build Temporal client options: %w", err)
	}

	tc, err = tsdkClient.NewLazyClient(tOptions)

	if err != nil {
		return fmt.Errorf("failed to create Temporal client: %w", err)
	}
	defer tc.Close()

	w := tsdkWorker.New(tc, tcfg.Queue, tsdkWorker.Options{
		WorkflowPanicPolicy:                tsdkWorker.FailWorkflow,
		MaxConcurrentActivityExecutionSize: cfg.GetMaxConcurrentActivityExecutionSize(),
		MaxConcurrentActivityTaskPollers:   cfg.GetMaxConcurrentActivityPollers(),
		MaxConcurrentWorkflowTaskPollers:   10,
	})

	siteClientPool := sc.NewClientPool(tcfg)

	log.Info().Str("Temporal Namespace", tcfg.Namespace).Msg("registering workflow and activities")

	// Register workflows
	switch tcfg.Namespace {
	case cwfn.CloudNamespace:
		// Workflows triggered by Cloud services
		w.RegisterWorkflow(vpcWorkflow.DeleteVpcByID)

		// Subnet workflows
		w.RegisterWorkflow(subnetWorkflow.DeleteSubnetByID)

		// Instance workflows
		w.RegisterWorkflow(instanceWorkflow.DeleteInstanceByID)
		w.RegisterWorkflow(instanceWorkflow.RebootInstanceByID)

		// User workflows
		w.RegisterWorkflow(userWorkflow.UpdateUserFromNGC)
		w.RegisterWorkflow(userWorkflow.UpdateUserFromNGCWithAuxiliaryID)

		// Site workflows
		w.RegisterWorkflow(siteWorkflow.DeleteSiteComponents)
		w.RegisterWorkflow(siteWorkflow.MonitorHealthForAllSites)
		w.RegisterWorkflow(siteWorkflow.MonitorTemporalCertExpirationForAllSites)
		w.RegisterWorkflow(siteWorkflow.MonitorSiteTemporalNamespaces)

		// SSHKeyGroup workflows
		w.RegisterWorkflow(sshKeyGroupWorkflow.SyncSSHKeyGroup)
		w.RegisterWorkflow(sshKeyGroupWorkflow.DeleteSSHKeyGroup)

		// InfiniBandPartition workflows
		w.RegisterWorkflow(ibpWorkflow.DeleteInfiniBandPartitionByID)
	case cwfn.SiteNamespace:
		// Deletes successful inventory workflows before the namespace retention would
		w.RegisterWorkflow(siteWorkflow.DeleteSuccessfulInventoryWorkflows)

		// Workflows triggered by Site Agent. Keep the inventory workflows in sync with
		// inventoryWorkflowTypes in pkg/activity/site/retention.go.
		// Machine Workflows
		w.RegisterWorkflow(machineWorkflow.UpdateMachineInventory)

		// VPC workflows
		w.RegisterWorkflow(vpcWorkflow.UpdateVpcInventory)

		// Subnet workflows
		w.RegisterWorkflow(subnetWorkflow.UpdateSubnetInventory)

		// Instance workflows
		w.RegisterWorkflow(instanceWorkflow.UpdateInstanceInventory)

		// Site workflows
		w.RegisterWorkflow(siteWorkflow.UpdateAgentCertExpiry)
		// V1 stays registered for the rollout window, where Cloud upgrades ahead of the Site
		// Agents still publishing it.
		w.RegisterWorkflow(siteWorkflow.UpdateSiteConfigInventory)
		w.RegisterWorkflow(siteWorkflow.UpdateSiteConfigInventoryV2)

		// SSHKeyGroup workflows
		w.RegisterWorkflow(sshKeyGroupWorkflow.UpdateSSHKeyGroupInventory)

		// InfiniBandPartition workflows
		w.RegisterWorkflow(ibpWorkflow.UpdateInfiniBandPartitionInventory)
		w.RegisterWorkflow(sxpWorkflow.UpdateSpectrumXPartitionInventory)

		// DhcpOptionSet workflows
		w.RegisterWorkflow(dhcpOptionSetWorkflow.UpdateDhcpOptionSetInventory)

		// Tenant workflow
		w.RegisterWorkflow(tenantWorkflow.UpdateTenantInventory)

		// InstanceType workflow
		w.RegisterWorkflow(instanceTypeWorkflow.UpdateInstanceTypeInventory)

		// NetworkSecurityGroup workflow
		w.RegisterWorkflow(networkSecurityGroupWorkflow.UpdateNetworkSecurityGroupInventory)

		// OS Image workflow
		w.RegisterWorkflow(osImageWorkflow.UpdateOsImageInventory)

		// Operating System inventory workflow (inbound reconcile from nico-core)
		w.RegisterWorkflow(osImageWorkflow.UpdateOperatingSystemInventory)

		// iPXE Template inventory workflow
		w.RegisterWorkflow(ipxeTemplateWorkflow.UpdateIpxeTemplateInventory)

		// VPC Prefix workflow
		w.RegisterWorkflow(vpcPrefixWorkflow.UpdateVpcPrefixInventory)
		w.RegisterWorkflow(sitePrefixWorkflow.UpdateSitePrefixInventory)

		// VPC Peering workflow
		w.RegisterWorkflow(vpcPeeringWorkflow.UpdateVpcPeeringInventory)

		// ExpectedMachine workflow
		w.RegisterWorkflow(expectedMachineWorkflow.UpdateExpectedMachineInventory)

		// ExpectedPowerShelf workflow
		w.RegisterWorkflow(expectedPowerShelfWorkflow.UpdateExpectedPowerShelfInventory)

		// ExpectedRack workflow
		w.RegisterWorkflow(expectedRackWorkflow.UpdateExpectedRackInventory)
		w.RegisterWorkflow(expectedRackGroupWorkflow.UpdateExpectedRackGroupInventory)

		// ExpectedSwitch workflow
		w.RegisterWorkflow(expectedSwitchWorkflow.UpdateExpectedSwitchInventory)

		// SKU workflow
		w.RegisterWorkflow(skuWorkflow.UpdateSkuInventory)

		// DPU Extension Service workflow
		w.RegisterWorkflow(dpuExtensionServiceWorkflow.UpdateDpuExtensionServiceInventory)

		// NVLink Logical Partition workflow
		w.RegisterWorkflow(nvLinkLogicalPartitionWorkflow.UpdateNVLinkLogicalPartitionInventory)
	}

	// Metric setup has to precede the activity registrations below, because the
	// activities hold their own metric handles and the worker will not accept a
	// registration once it is running. Only serving can wait for the goroutine
	// further down.
	mconfig := cfg.GetMetricsConfig()

	var reg *prometheus.Registry
	var siteHealthMetrics *cwm.SiteHealthMetrics

	if mconfig.Enabled {
		reg = prometheus.NewRegistry()
		reg.MustRegister(collectors.NewGoCollector())

		// Register core metrics
		cwm.NewCoreMetrics(reg, mconfig.Namespace, tcfg.Namespace)

		// Published by the Site health monitor cron, which runs on the Cloud queue.
		siteHealthMetrics = cwm.NewSiteHealthMetrics(reg, mconfig.Namespace)

		if tcfg.Namespace == cwfn.CloudNamespace {
			cwm.NewPendingExpectedMachineBatchMetrics(reg, dbSession, mconfig.Namespace)
		}

		if tcfg.Namespace == cwfn.SiteNamespace {
			// The inventory workflows that report these metrics only run here.

			// Register common inventory metrics activity
			inventoryMetricsManager := cwm.NewManageInventoryMetrics(reg, dbSession, mconfig.Namespace)
			w.RegisterActivity(inventoryMetricsManager)

			// Register inventory operation metrics activity
			vpcLifecycleMetricsManager := vpcActivity.NewManageVpcLifecycleMetrics(reg, dbSession, mconfig.Namespace)
			w.RegisterActivity(&vpcLifecycleMetricsManager)

			subnetLifecycleMetricsManager := subnetActivity.NewManageSubnetLifecycleMetrics(reg, dbSession, mconfig.Namespace)
			w.RegisterActivity(&subnetLifecycleMetricsManager)

			instanceLifecycleMetricsManager := instanceActivity.NewManageInstanceLifecycleMetrics(reg, dbSession, mconfig.Namespace)
			w.RegisterActivity(&instanceLifecycleMetricsManager)
		}
	}

	// Register activities
	// Common activities
	machineManager := machineActivity.NewManageMachine(dbSession, siteClientPool)
	w.RegisterActivity(&machineManager)

	vpcManager := vpcActivity.NewManageVpc(dbSession, siteClientPool, tc)
	w.RegisterActivity(&vpcManager)

	subnetManager := subnetActivity.NewManageSubnet(dbSession, siteClientPool, tc)
	w.RegisterActivity(&subnetManager)

	instanceManager := instanceActivity.NewManageInstance(dbSession, siteClientPool, tc, cfg)
	w.RegisterActivity(&instanceManager)

	siteManager := siteActivity.NewManageSite(dbSession, siteClientPool, tc, cfg, siteHealthMetrics)
	w.RegisterActivity(&siteManager)

	sshKeyGroupManager := sshKeyGroupActivity.NewManageSSHKeyGroup(dbSession, siteClientPool)
	w.RegisterActivity(&sshKeyGroupManager)

	ibpManager := ibpActivity.NewManageInfiniBandPartition(dbSession, siteClientPool)
	w.RegisterActivity(&ibpManager)

	sxpManager := sxpActivity.NewManageSpectrumXPartition(dbSession, siteClientPool)
	w.RegisterActivity(&sxpManager)

	dhcpOptionSetManager := dhcpOptionSetActivity.NewManageDhcpOptionSet(dbSession)
	w.RegisterActivity(&dhcpOptionSetManager)

	tenantManager := tenantActivity.NewManageTenant(dbSession, siteClientPool)
	w.RegisterActivity(&tenantManager)

	instanceTypeManager := instanceTypeActivity.NewManageInstanceType(dbSession, siteClientPool)
	w.RegisterActivity(&instanceTypeManager)

	networkSecurityGroupManager := networkSecurityGroupActivity.NewManageNetworkSecurityGroup(dbSession, siteClientPool)
	w.RegisterActivity(&networkSecurityGroupManager)

	osImageManager := osImageActivity.NewManageOsImage(dbSession, siteClientPool)
	w.RegisterActivity(&osImageManager)

	ipxeTemplateManager := ipxeTemplateActivity.NewManageIpxeTemplate(dbSession, siteClientPool)
	w.RegisterActivity(&ipxeTemplateManager)

	vpcPrefixManager := vpcPrefixActivity.NewManageVpcPrefix(dbSession, siteClientPool)
	w.RegisterActivity(&vpcPrefixManager)
	sitePrefixManager := sitePrefixActivity.NewManageSitePrefix(dbSession)
	w.RegisterActivity(&sitePrefixManager)

	vpcPeeringManager := vpcPeeringActivity.NewManageVpcPeering(dbSession, siteClientPool)
	w.RegisterActivity(&vpcPeeringManager)

	// ExpectedMachine activities
	expectedMachineManager := expectedMachineActivity.NewManageExpectedMachine(dbSession, siteClientPool)
	w.RegisterActivity(&expectedMachineManager)

	// ExpectedPowerShelf activities
	expectedPowerShelfManager := expectedPowerShelfActivity.NewManageExpectedPowerShelf(dbSession, siteClientPool)
	w.RegisterActivity(&expectedPowerShelfManager)

	// ExpectedRack activities
	expectedRackManager := expectedRackActivity.NewManageExpectedRack(dbSession, siteClientPool)
	w.RegisterActivity(&expectedRackManager)
	expectedRackGroupManager := expectedRackGroupActivity.NewManageExpectedRackGroup(dbSession, siteClientPool)
	w.RegisterActivity(&expectedRackGroupManager)

	// ExpectedSwitch activities
	expectedSwitchManager := expectedSwitchActivity.NewManageExpectedSwitch(dbSession, siteClientPool)
	w.RegisterActivity(&expectedSwitchManager)

	// SKU activities
	skuManager := skuActivity.NewManageSku(dbSession, siteClientPool)
	w.RegisterActivity(&skuManager)

	// DPU Extension Service activities
	dpuExtensionServiceManager := dpuExtensionServiceActivity.NewManageDpuExtensionService(dbSession, siteClientPool)
	w.RegisterActivity(&dpuExtensionServiceManager)

	// NVLink Logical Partition activities
	nvLinkLogicalPartitionManager := nvLinkLogicalPartitionActivity.NewManageNVLinkLogicalPartition(dbSession, siteClientPool)
	w.RegisterActivity(&nvLinkLogicalPartitionManager)

	if tcfg.Namespace == cwfn.CloudNamespace {
		// User activities
		userManager := userActivity.NewManageUser(dbSession, cfg)
		w.RegisterActivity(&userManager)
	}

	if tcfg.Namespace == cwfn.SiteNamespace {
		// Inventory retention activities
		inventoryRetentionManager := siteActivity.NewManageInventoryRetention(tc, cfg.GetTemporalSiteNamespaceSuccessfulInventoryRetention())
		w.RegisterActivity(&inventoryRetentionManager)
	}

	// A failing health or metrics server stops the worker so the failure
	// leaves through run instead of a panic in a goroutine.
	serveErrs := make(chan error, 2)
	serve := func(name, addr string, handler http.Handler) {
		go func() {
			log.Info().Msgf("starting %s server", name)
			if err := http.ListenAndServe(addr, handler); err != nil {
				serveErrs <- fmt.Errorf("%s server on %s: %w", name, addr, err)
			}
		}()
	}

	hconfig := cfg.GetHealthzConfig()
	if hconfig.Enabled {
		serve("health check API", hconfig.GetListenAddr(), newHealthServeMux())
	}

	if mconfig.Enabled {
		serve("Prometheus metrics", mconfig.GetListenAddr(), newMetricsServeMux(reg))
	}

	interrupt := make(chan interface{}, 1)
	go func() {
		select {
		case <-tsdkWorker.InterruptCh():
		case err := <-serveErrs:
			serveErrs <- err
		}
		interrupt <- struct{}{}
	}()

	// This has to run before w.Run, which blocks until the worker shuts down
	if tcfg.Namespace == cwfn.SiteNamespace {
		siteRetention := cfg.GetTemporalSiteNamespaceRetention()
		if siteRetention > 0 {
			// The worker's certificate may not be allowed to update the namespace, so a failure only logs
			tnc, nerr := tsdkClient.NewNamespaceClient(tOptions)
			if nerr != nil {
				log.Warn().Err(nerr).Msg("failed to create Temporal namespace client")
			} else {
				rctx, cancel := context.WithTimeout(ctx, cwfn.RetentionUpdateTimeout)
				nerr = cwfn.EnsureRetention(rctx, tnc, tcfg.Namespace, siteRetention)
				cancel()
				tnc.Close()
				if nerr != nil {
					log.Warn().Err(nerr).Msg("failed to ensure Site namespace retention")
				}
			}
		}
	}

	// Start listening to the Task Queue
	log.Info().Str("Temporal Namespace", tcfg.Namespace).Msg("starting Temporal worker")
	err = runWorker(ctx, tc, w, tcfg.Namespace, cfg.GetTemporalSiteNamespaceSuccessfulInventoryRetention(), interrupt)
	if err != nil {
		return fmt.Errorf("failed to run worker for Temporal namespace %s: %w", tcfg.Namespace, err)
	}
	select {
	case err := <-serveErrs:
		return err
	default:
	}

	// NOTE: Log messages past this point do not show up in the log output
	return nil
}

// newHealthServeMux serves the health status on GET and HEAD only, so any
// other method gets 405 rather than a healthy response.
func newHealthServeMux() *http.ServeMux {
	mux := http.NewServeMux()
	mux.HandleFunc("GET /healthz", cwfh.StatusHandler)
	mux.HandleFunc("GET /readyz", cwfh.StatusHandler)
	return mux
}

func newMetricsServeMux(reg *prometheus.Registry) *http.ServeMux {
	mux := http.NewServeMux()
	mux.Handle("GET /metrics", promhttp.HandlerFor(reg, promhttp.HandlerOpts{Registry: reg}))
	return mux
}

// runWorker triggers the cron workflows of the worker's namespace, then runs w until interruptCh
// fires. w.Run blocks until the worker stops, so the crons have to be triggered before it.
// ExecuteWorkflow returns the existing run of a cron that is already running, so every
// start can trigger them. A trigger that still fails after the SDK's retries returns
// before the worker runs, so the pod restarts and triggers the crons again. A zero
// successfulInventoryRetention leaves out the Site worker's successful inventory cleanup.
func runWorker(ctx context.Context, tc tsdkClient.Client, w tsdkWorker.Worker, namespace string, successfulInventoryRetention time.Duration, interruptCh <-chan interface{}) error {
	if namespace == cwfn.CloudNamespace {
		_, err := siteWorkflow.ExecuteMonitorHealthForAllSitesWorkflow(ctx, tc)
		if err != nil {
			return fmt.Errorf("failed to trigger Site Health Monitor workflow: %w", err)
		}

		// Trigger MonitorTemporalCertExpirationForAllSites
		_, err = siteWorkflow.ExecuteMonitorTemporalCertExpirationForAllSites(ctx, tc)
		if err != nil {
			return fmt.Errorf("failed to trigger Temporal Cert Expiration Monitor workflow: %w", err)
		}

		// Trigger MonitorSiteTemporalNamespaces
		_, err = siteWorkflow.ExecuteMonitorSiteTemporalNamespaces(ctx, tc)
		if err != nil {
			return fmt.Errorf("failed to trigger Monitor Site Temporal Namespaces workflow: %w", err)
		}
	}

	if namespace == cwfn.SiteNamespace && successfulInventoryRetention > 0 {
		_, err := siteWorkflow.ExecuteDeleteSuccessfulInventoryWorkflows(ctx, tc)
		if err != nil {
			return fmt.Errorf("failed to trigger Delete Successful Inventory Workflows workflow: %w", err)
		}
	}

	return w.Run(interruptCh)
}
