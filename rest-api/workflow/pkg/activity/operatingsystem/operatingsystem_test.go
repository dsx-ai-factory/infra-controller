// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package operatingsystem

import (
	"context"
	"reflect"
	"strings"
	"sync"
	"testing"
	"time"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	sc "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/client/site"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"github.com/uptrace/bun"

	"github.com/google/uuid"

	"github.com/NVIDIA/infra-controller/rest-api/workflow/internal/config"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/util"
	"google.golang.org/protobuf/types/known/timestamppb"

	"os"

	tmocks "go.temporal.io/sdk/mocks"

	"go.temporal.io/sdk/testsuite"
)

// The activity's association scan determines the snapshot used by this inventory.
type imageInventoryReadHook struct{}

func (imageInventoryReadHook) BeforeQuery(ctx context.Context, _ *bun.QueryEvent) context.Context {
	return ctx
}

func (imageInventoryReadHook) AfterQuery(ctx context.Context, event *bun.QueryEvent) {
	afterRead, ok := ctx.Value(imageInventoryReadHook{}).(func())
	if !ok || event.Err != nil || event.Model == nil {
		return
	}
	rows, ok := event.Model.Value().(*[]cdbm.OperatingSystemSiteAssociation)
	if ok && len(*rows) > 0 {
		afterRead()
	}
}

// imageHistoryFailureHook observes the injected failures even though their
// transactions roll back and leave no persisted history to inspect.
type imageHistoryFailureHook struct{}

func (imageHistoryFailureHook) BeforeQuery(ctx context.Context, _ *bun.QueryEvent) context.Context {
	return ctx
}

func (imageHistoryFailureHook) AfterQuery(ctx context.Context, event *bun.QueryEvent) {
	failures, ok := ctx.Value(imageHistoryFailureHook{}).(map[string]int)
	if !ok || event.Err == nil || event.Model == nil {
		return
	}
	detail, ok := event.Model.Value().(*cdbm.StatusDetail)
	if ok && strings.Contains(event.Err.Error(), "injected inventory history failure") {
		failures[detail.EntityID]++
	}
}

func TestManageOsImage_UpdateOsImagesInDB(t *testing.T) {
	dbSession := util.TestInitDB(t)
	defer dbSession.Close()

	util.TestSetupSchema(t, dbSession)

	ipOrg := "test-provider-org"
	ipRoles := []string{"FORGE_PROVIDER_ADMIN"}

	ipu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg}, ipRoles)
	ip := util.TestBuildInfrastructureProvider(t, dbSession, "test-provider", ipOrg, ipu)

	tnOrg := "test-tenant-org"
	tnRoles := []string{"FORGE_TENANT_ADMIN"}

	tnu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{tnOrg}, tnRoles)

	tn := util.TestBuildTenant(t, dbSession, "test-tenant", tnOrg, nil, tnu)
	assert.NotNil(t, tn)

	st1 := util.TestBuildSite(t, dbSession, ip, "test-site-1", cdbm.SiteStatusRegistered, nil, ipu)
	assert.NotNil(t, st1)

	st2 := util.TestBuildSite(t, dbSession, ip, "test-site-2", cdbm.SiteStatusRegistered, nil, ipu)
	assert.NotNil(t, st2)

	st3 := util.TestBuildSite(t, dbSession, ip, "test-site-3", cdbm.SiteStatusRegistered, nil, ipu)
	assert.NotNil(t, st3)

	st4 := util.TestBuildSite(t, dbSession, ip, "test-site-4", cdbm.SiteStatusRegistered, nil, ipu)
	assert.NotNil(t, st4)

	st5 := util.TestBuildSite(t, dbSession, ip, "test-site-5", cdbm.SiteStatusRegistered, nil, ipu)
	assert.NotNil(t, st5)
	st6 := util.TestBuildSite(t, dbSession, ip, "test-site-6", cdbm.SiteStatusRegistered, nil, ipu)
	assert.NotNil(t, st6)
	st7 := util.TestBuildSite(t, dbSession, ip, "test-site-7", cdbm.SiteStatusRegistered, nil, ipu)
	assert.NotNil(t, st7)
	for _, site := range []*cdbm.Site{st5, st6, st7} {
		tenantSite := util.TestBuildTenantSiteAssociation(t, dbSession, tn.Org, tn.ID, site.ID, tnu.ID)
		assert.NotNil(t, tenantSite)
		allocation := util.TestBuildAllocation(t, dbSession, ip, tn, site, "image-os-recovery-"+site.Name)
		assert.NotNil(t, allocation)
	}

	// Build OsImage1
	os1 := util.TestBuildImageOperatingSystem(t, dbSession, &ip.ID, &tn.ID, "test-OsImage-1", tnOrg, nil, cdbm.OperatingSystemStatusSyncing)
	assert.NotNil(t, os1)

	// Build OperatingSystemSiteAssociation1
	ossa1 := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, os1.ID, st1.ID, cdbm.OperatingSystemSiteAssociationStatusSyncing, "12312312434233425", true)
	assert.NotNil(t, ossa1)

	// Build OsImage3
	os3 := util.TestBuildImageOperatingSystem(t, dbSession, &ip.ID, &tn.ID, "test-OsImage-3", tnOrg, nil, cdbm.OperatingSystemStatusSyncing)
	assert.NotNil(t, os1)

	// Build OperatingSystemSiteAssociation3
	ossa3 := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, os3.ID, st1.ID, cdbm.OperatingSystemSiteAssociationStatusSyncing, "123123112d2434233425", true)
	assert.NotNil(t, ossa3)

	// Build OsImage5
	os5 := util.TestBuildImageOperatingSystem(t, dbSession, &ip.ID, &tn.ID, "test-OsImage-5", tnOrg, nil, cdbm.OperatingSystemStatusDeleting)
	assert.NotNil(t, os5)

	// Build OperatingSystemSiteAssociation5
	ossa5 := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, os5.ID, st1.ID, cdbm.OperatingSystemSiteAssociationStatusDeleting, "123123112d24342as33425", true)
	assert.NotNil(t, ossa5)

	// Build OsImage9
	os9 := util.TestBuildImageOperatingSystem(t, dbSession, &ip.ID, &tn.ID, "test-OsImage-9", tnOrg, nil, cdbm.OperatingSystemStatusDeleting)
	assert.NotNil(t, os9)

	// Build OsImage7
	os7 := util.TestBuildImageOperatingSystem(t, dbSession, &ip.ID, &tn.ID, "test-OsImage-7", tnOrg, nil, cdbm.OperatingSystemStatusSyncing)
	assert.NotNil(t, os7)

	// Build OperatingSystemSiteAssociation7
	ossa7 := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, os7.ID, st1.ID, cdbm.OperatingSystemSiteAssociationStatusSyncing, "123123112d24342as33425234", false)
	assert.NotNil(t, ossa7)

	// Build OsImage2
	os2 := util.TestBuildImageOperatingSystem(t, dbSession, &ip.ID, &tn.ID, "test-OsImage-2", tnOrg, nil, cdbm.OperatingSystemStatusReady)
	assert.NotNil(t, os1)

	// Build OperatingSystemSiteAssociation2
	ossa2 := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, os2.ID, st2.ID, cdbm.OperatingSystemSiteAssociationStatusSynced, "12312312434awsdq212", true)
	assert.NotNil(t, ossa2)

	// Build OsImage4
	os4 := util.TestBuildImageOperatingSystem(t, dbSession, &ip.ID, &tn.ID, "test-OsImage-4", tnOrg, nil, cdbm.OperatingSystemStatusDeleting)
	assert.NotNil(t, os1)

	// Build OperatingSystemSiteAssociation4
	ossa4 := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, os4.ID, st2.ID, cdbm.OperatingSystemSiteAssociationStatusDeleting, "12312312434awsdq212", true)
	assert.NotNil(t, ossa4)

	tSiteClientPool := util.TestTemporalSiteClientPool(t)
	assert.NotNil(t, tSiteClientPool)

	temporalsuit := testsuite.WorkflowTestSuite{}
	env := temporalsuit.NewTestWorkflowEnvironment()

	type fields struct {
		dbSession      *cdb.Session
		siteClientPool *sc.ClientPool
		env            *testsuite.TestWorkflowEnvironment
	}

	type args struct {
		ctx              context.Context
		osImageInventory *corev1.OsImageInventory
		readyoss         []uuid.UUID
		deletedoss       []uuid.UUID
		erroross         []uuid.UUID
		site             *cdbm.Site
	}

	recoveredID := uuid.New()
	recoveredName := "recovered-site-image"
	recoveredDescription := "reported only by Site inventory"
	authType := cdbm.OperatingSystemAuthTypeBearer
	authToken := "inventory-token"
	rootFsID := "rootfs-id"
	rootFsLabel := "rootfs"
	bootDisk := "/dev/nvme0n1"
	recoveryInventory := &corev1.OsImageInventory{
		OsImages: []*corev1.OsImage{{
			Attributes: &corev1.OsImageAttributes{
				Id:                   &corev1.UUID{Value: recoveredID.String()},
				SourceUrl:            "https://example.invalid/recovered.img",
				Digest:               "sha256:recovered",
				TenantOrganizationId: tn.Org,
				CreateVolume:         true,
				Name:                 &recoveredName,
				Description:          &recoveredDescription,
				AuthType:             &authType,
				AuthToken:            &authToken,
				RootfsId:             &rootFsID,
				RootfsLabel:          &rootFsLabel,
				BootDisk:             &bootDisk,
			},
			Status: corev1.OsImageStatus_ImageReady,
		}},
		InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
		InventoryPage: &corev1.InventoryPage{
			CurrentPage: 1,
			TotalPages:  1,
			PageSize:    1,
			TotalItems:  1,
			ItemIds:     []string{recoveredID.String()},
		},
	}
	failedRecoveredID := uuid.New()
	failedRecoveredName := "failed-recovered-image"
	failedRecoveryInventory := &corev1.OsImageInventory{
		OsImages: []*corev1.OsImage{{
			Attributes: &corev1.OsImageAttributes{
				Id:                   &corev1.UUID{Value: failedRecoveredID.String()},
				SourceUrl:            "https://example.invalid/failed.img",
				Digest:               "sha256:failed",
				TenantOrganizationId: tn.Org,
				Name:                 &failedRecoveredName,
			},
			Status: corev1.OsImageStatus_ImageFailed,
		}},
		InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
	}
	deletedParentOS := util.TestBuildImageOperatingSystem(t, dbSession, &ip.ID, &tn.ID, "deleted-parent-image", tn.Org, nil, cdbm.OperatingSystemStatusDeleting)
	survivingAssociation := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, deletedParentOS.ID, st7.ID, cdbm.OperatingSystemSiteAssociationStatusSynced, "surviving-version", false)
	require.NoError(t, cdbm.NewOperatingSystemDAO(dbSession).Delete(context.Background(), nil, deletedParentOS.ID))
	util.TestInventoryAgeDeletedTimestamp(context.Background(), t, dbSession, &cdbm.OperatingSystem{}, deletedParentOS.ID)
	deletedParentName := "restored-deleted-parent"
	deletedParentInventory := &corev1.OsImageInventory{
		OsImages: []*corev1.OsImage{{
			Attributes: &corev1.OsImageAttributes{
				Id:                   &corev1.UUID{Value: deletedParentOS.ID.String()},
				SourceUrl:            "https://example.invalid/restored-parent.img",
				Digest:               "sha256:restored-parent",
				TenantOrganizationId: tn.Org,
				Name:                 &deletedParentName,
			},
			Status: corev1.OsImageStatus_ImageReady,
		}},
		InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
	}

	raceSite := util.TestBuildSite(t, dbSession, ip, "concurrent-inventory", cdbm.SiteStatusRegistered, nil, ipu)
	stuckSite := util.TestBuildSite(t, dbSession, ip, "stuck-delete", cdbm.SiteStatusRegistered, nil, ipu)
	racingOS := util.TestBuildImageOperatingSystem(t, dbSession, nil, &tn.ID, "syncing-delete", tnOrg, nil, cdbm.OperatingSystemStatusSyncing)
	racingAssociation := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, racingOS.ID, raceSite.ID, cdbm.OperatingSystemSiteAssociationStatusSyncing, "v1", false)
	stuckOS := util.TestBuildImageOperatingSystem(t, dbSession, nil, &tn.ID, "stuck-delete", tnOrg, nil, cdbm.OperatingSystemStatusDeleting)
	stuckAssociation := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, stuckOS.ID, stuckSite.ID, cdbm.OperatingSystemSiteAssociationStatusError, "v1", true)
	otherAssociation := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, stuckOS.ID, raceSite.ID, cdbm.OperatingSystemSiteAssociationStatusError, "v1", true)
	observedOS := util.TestBuildImageOperatingSystem(t, dbSession, nil, &tn.ID, "concurrent-ready", tnOrg, nil, cdbm.OperatingSystemStatusSyncing)
	observedAssociation := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, observedOS.ID, raceSite.ID, cdbm.OperatingSystemSiteAssociationStatusSyncing, "v1", false)
	previouslyMissing := util.TestBuildImageOperatingSystem(t, dbSession, nil, &tn.ID, "present-failed-image", tnOrg, nil, cdbm.OperatingSystemStatusError)
	missingAssociation := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, previouslyMissing.ID, raceSite.ID, cdbm.OperatingSystemSiteAssociationStatusError, "v1", true)
	failureSite := util.TestBuildSite(t, dbSession, ip, "inventory-write-failure", cdbm.SiteStatusRegistered, nil, ipu)
	failedReportedOS := util.TestBuildImageOperatingSystem(t, dbSession, nil, &tn.ID, "failed-ready-write", tnOrg, nil, cdbm.OperatingSystemStatusSyncing)
	failedReportedAssociation := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, failedReportedOS.ID, failureSite.ID, cdbm.OperatingSystemSiteAssociationStatusSyncing, "v1", false)
	failedMissingOS := util.TestBuildImageOperatingSystem(t, dbSession, nil, &tn.ID, "failed-missing-write", tnOrg, nil, cdbm.OperatingSystemStatusSyncing)
	failedMissingAssociation := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, failedMissingOS.ID, failureSite.ID, cdbm.OperatingSystemSiteAssociationStatusSyncing, "v1", false)
	statusSite := util.TestBuildSite(t, dbSession, ip, "changed-parent-status", cdbm.SiteStatusRegistered, nil, ipu)
	changedParent := util.TestBuildImageOperatingSystem(t, dbSession, nil, &tn.ID, "changed-parent-status", tnOrg, nil, cdbm.OperatingSystemStatusDeleting)
	changedParentAssociation := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, changedParent.ID, statusSite.ID, cdbm.OperatingSystemSiteAssociationStatusError, "v1", true)
	flagSite := util.TestBuildSite(t, dbSession, ip, "reported-deleting-image", cdbm.SiteStatusRegistered, nil, ipu)
	flagOS := util.TestBuildImageOperatingSystem(t, dbSession, nil, &tn.ID, "reported-deleting-image", tnOrg, nil, cdbm.OperatingSystemStatusDeleting)
	flagAssociation := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, flagOS.ID, flagSite.ID, cdbm.OperatingSystemSiteAssociationStatusDeleting, "v1", true)
	typeSite := util.TestBuildSite(t, dbSession, ip, "image-and-ipxe", cdbm.SiteStatusRegistered, nil, ipu)
	// An image OS whose association will legitimately be flagged missing.
	imgOS := util.TestBuildImageOperatingSystem(t, dbSession, &ip.ID, &tn.ID, "test-image-os", tnOrg, nil, cdbm.OperatingSystemStatusReady)
	imgOssa := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, imgOS.ID, typeSite.ID, cdbm.OperatingSystemSiteAssociationStatusSynced, "img-v1", false)

	// An iPXE OS owned by the OperatingSystem reconcile; it must be ignored here.
	ipxeOS := &cdbm.OperatingSystem{
		ID:                       uuid.New(),
		Name:                     "test-ipxe-os",
		Org:                      ipOrg,
		InfrastructureProviderID: &ip.ID,
		Type:                     cdbm.OperatingSystemTypeIPXE,
		IpxeScript:               cutil.GetPtr("#!ipxe\nboot"),
		Status:                   cdbm.OperatingSystemStatusReady,
		CreatedBy:                uuid.New(),
	}
	_, err := dbSession.DB.NewInsert().Model(ipxeOS).Exec(context.Background())
	require.NoError(t, err)
	ipxeOssa := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, ipxeOS.ID, typeSite.ID, cdbm.OperatingSystemSiteAssociationStatusSynced, "ipxe-v1", false)

	// Backdate both associations past the inventory-receipt grace window so the
	// missing-on-Site path is reachable.
	past := time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval * 2))
	_, err = dbSession.DB.Exec("UPDATE operating_system_site_association SET created = ? WHERE id IN (?, ?)", past, imgOssa.ID.String(), ipxeOssa.ID.String())
	require.NoError(t, err)

	historyFailures := map[string]int{}
	const historyFailureCleanup = `DROP TRIGGER IF EXISTS test_fail_image_history ON status_detail;
DROP FUNCTION IF EXISTS test_fail_image_history()`
	readyInventory := func(id uuid.UUID) *corev1.OsImageInventory {
		return &corev1.OsImageInventory{
			InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			OsImages: []*corev1.OsImage{{
				Attributes: &corev1.OsImageAttributes{Id: &corev1.UUID{Value: id.String()}},
				Status:     corev1.OsImageStatus_ImageReady,
			}},
			InventoryPage: &corev1.InventoryPage{CurrentPage: 1, TotalPages: 2, TotalItems: 2},
		}
	}
	dbSession.DB.AddQueryHook(imageInventoryReadHook{})
	dbSession.DB.AddQueryHook(imageHistoryFailureHook{})

	tests := []struct {
		name             string
		before           func(*testing.T)
		afterRead        func(*testing.T)
		lockContention   bool
		failFinalization bool
		fields           fields
		args             args
		check            func(*testing.T, *ManageOsImage, []uuid.UUID)
	}{
		{
			name: "test OS Image inventory return success status",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx: context.Background(),
				osImageInventory: &corev1.OsImageInventory{
					OsImages: []*corev1.OsImage{
						{
							Attributes: &corev1.OsImageAttributes{
								Id: &corev1.UUID{Value: ossa1.OperatingSystemID.String()},
							},
							Status: corev1.OsImageStatus_ImageReady,
						},
						{
							Attributes: &corev1.OsImageAttributes{
								Id: &corev1.UUID{Value: ossa3.OperatingSystemID.String()},
							},
							Status: corev1.OsImageStatus_ImageReady,
						},
						{
							Attributes: &corev1.OsImageAttributes{
								Id: &corev1.UUID{Value: ossa7.OperatingSystemID.String()},
							},
							Status: corev1.OsImageStatus_ImageReady,
						},
					},
					Timestamp: timestamppb.Now(),
					InventoryPage: &corev1.InventoryPage{
						CurrentPage: 1,
						TotalPages:  1,
						PageSize:    1,
						TotalItems:  3,
						ItemIds:     []string{os1.ID.String(), os3.ID.String(), os7.ID.String()},
					},
				},
				site: st1,
				readyoss: []uuid.UUID{
					os1.ID,
					os3.ID,
					os7.ID,
				},
				deletedoss: []uuid.UUID{
					os5.ID,
				},
			},
		},
		{
			name: "test OS Image inventory return nil successfully delete os image",
			before: func(t *testing.T) {
				association := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, os9.ID, st1.ID, cdbm.OperatingSystemSiteAssociationStatusDeleting, "empty-inventory", true)
				_, err := cdbm.NewOperatingSystemSiteAssociationDAO(dbSession).GetByID(t.Context(), nil, association.ID, nil)
				require.NoError(t, err)
			},
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx: context.Background(),
				osImageInventory: &corev1.OsImageInventory{
					OsImages:  []*corev1.OsImage{},
					Timestamp: timestamppb.Now(),
					InventoryPage: &corev1.InventoryPage{
						CurrentPage: 1,
						TotalPages:  0,
						PageSize:    25,
						TotalItems:  0,
						ItemIds:     []string{},
					},
				},
				site:     st1,
				readyoss: []uuid.UUID{},
				deletedoss: []uuid.UUID{
					os9.ID,
				},
			},
		},
		{
			name: "test OS Image inventory returned failed status",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx: context.Background(),
				osImageInventory: &corev1.OsImageInventory{
					OsImages: []*corev1.OsImage{
						{
							Attributes: &corev1.OsImageAttributes{
								Id: &corev1.UUID{Value: ossa2.OperatingSystemID.String()},
							},
							Status: corev1.OsImageStatus_ImageFailed,
						},
						{
							Attributes: &corev1.OsImageAttributes{
								Id: &corev1.UUID{Value: ossa4.OperatingSystemID.String()},
							},
							Status: corev1.OsImageStatus_ImageFailed,
						},
					},
				},
				deletedoss: []uuid.UUID{
					os4.ID,
				},
				erroross: []uuid.UUID{
					os2.ID,
				},
				site: st2,
			},
		},
		{
			name:   "a stale missing report preserves newer status and presence observations",
			fields: fields{dbSession: dbSession, siteClientPool: tSiteClientPool},
			args: args{ctx: context.Background(), site: raceSite, osImageInventory: &corev1.OsImageInventory{
				InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
				InventoryPage:   &corev1.InventoryPage{CurrentPage: 2, TotalPages: 2, TotalItems: 1, ItemIds: []string{stuckOS.ID.String()}},
			}},
			before: func(t *testing.T) {
				backdateOssaCreated(t.Context(), t, dbSession, observedOS.ID, 2*cutil.DefaultInventoryReceiptInterval)
				backdateOssaCreated(t.Context(), t, dbSession, previouslyMissing.ID, 2*cutil.DefaultInventoryReceiptInterval)
			},
			afterRead: func(t *testing.T) {
				manager := NewManageOsImage(dbSession, tSiteClientPool)
				inventory := readyInventory(observedOS.ID)
				inventory.OsImages = append(inventory.OsImages, &corev1.OsImage{
					Attributes: &corev1.OsImageAttributes{Id: &corev1.UUID{Value: previouslyMissing.ID.String()}},
					Status:     corev1.OsImageStatus_ImageFailed,
				})
				updatedIDs, err := manager.UpdateOsImagesInDB(t.Context(), raceSite.ID, inventory)
				require.NoError(t, err)
				assert.Contains(t, updatedIDs, observedOS.ID)
				assert.Contains(t, updatedIDs, previouslyMissing.ID)
			},
			check: func(t *testing.T, _ *ManageOsImage, updatedIDs []uuid.UUID) {
				assert.NotContains(t, updatedIDs, observedOS.ID)
				assert.NotContains(t, updatedIDs, previouslyMissing.ID)
				association, err := cdbm.NewOperatingSystemSiteAssociationDAO(dbSession).GetByID(t.Context(), nil, observedAssociation.ID, nil)
				require.NoError(t, err)
				assert.Equal(t, cdbm.OperatingSystemSiteAssociationStatusSynced, association.Status)
				assert.False(t, association.IsMissingOnSite)
				details, _, err := cdbm.NewStatusDetailDAO(dbSession).GetAll(t.Context(), nil,
					cdbm.StatusDetailFilterInput{EntityIDs: []string{association.ID.String()}}, paginator.PageInput{})
				require.NoError(t, err)
				require.Len(t, details, 1)
				assert.Equal(t, cdbm.OperatingSystemSiteAssociationStatusSynced, details[0].Status)

				found, err := cdbm.NewOperatingSystemSiteAssociationDAO(dbSession).GetByID(t.Context(), nil, missingAssociation.ID, nil)
				require.NoError(t, err)
				assert.Equal(t, cdbm.OperatingSystemSiteAssociationStatusError, found.Status)
				assert.False(t, found.IsMissingOnSite, "the reported image stayed Error when its missing flag cleared")
				_, count, err := cdbm.NewStatusDetailDAO(dbSession).GetAll(t.Context(), nil,
					cdbm.StatusDetailFilterInput{EntityIDs: []string{found.ID.String()}}, paginator.PageInput{})
				require.NoError(t, err)
				assert.Zero(t, count, "clearing only the missing flag must not add status history")
			},
		},
		{
			name:   "failed inventory history writes roll back state and return no updated IDs",
			fields: fields{dbSession: dbSession, siteClientPool: tSiteClientPool},
			args: args{ctx: context.WithValue(context.Background(), imageHistoryFailureHook{}, historyFailures), site: failureSite, osImageInventory: &corev1.OsImageInventory{
				InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
				OsImages: []*corev1.OsImage{{
					Attributes: &corev1.OsImageAttributes{Id: &corev1.UUID{Value: failedReportedOS.ID.String()}},
					Status:     corev1.OsImageStatus_ImageReady,
				}},
			}},
			before: func(t *testing.T) {
				backdateOssaCreated(t.Context(), t, dbSession, failedMissingOS.ID, 2*cutil.DefaultInventoryReceiptInterval)
				t.Cleanup(func() {
					_, err := dbSession.DB.ExecContext(context.Background(), historyFailureCleanup)
					require.NoError(t, err)
				})
				_, err := dbSession.DB.ExecContext(t.Context(), historyFailureCleanup)
				require.NoError(t, err)
				// Fail the history insert after each association update to prove the
				// activity reports only transactions that commit both writes.
				_, err = dbSession.DB.ExecContext(t.Context(), `CREATE OR REPLACE FUNCTION test_fail_image_history() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'injected inventory history failure';
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER test_fail_image_history BEFORE INSERT ON status_detail
FOR EACH ROW EXECUTE FUNCTION test_fail_image_history()`)
				require.NoError(t, err)
			},
			check: func(t *testing.T, manager *ManageOsImage, updatedIDs []uuid.UUID) {
				assert.Empty(t, updatedIDs)
				for _, original := range []*cdbm.OperatingSystemSiteAssociation{failedReportedAssociation, failedMissingAssociation} {
					assert.Equal(t, 1, historyFailures[original.ID.String()], "each inventory write must reach its injected history failure")
					stored, err := cdbm.NewOperatingSystemSiteAssociationDAO(dbSession).GetByID(t.Context(), nil, original.ID, nil)
					require.NoError(t, err)
					assert.Equal(t, original.Status, stored.Status)
					assert.Equal(t, original.IsMissingOnSite, stored.IsMissingOnSite)
					_, count, err := cdbm.NewStatusDetailDAO(dbSession).GetAll(t.Context(), nil,
						cdbm.StatusDetailFilterInput{EntityIDs: []string{original.ID.String()}}, paginator.PageInput{})
					require.NoError(t, err)
					assert.Zero(t, count)
				}

				// Releasing the same failure proves both paths can commit and return
				// their IDs, including the image missing from the inventory.
				_, err := dbSession.DB.ExecContext(t.Context(), historyFailureCleanup)
				require.NoError(t, err)
				inventory := readyInventory(failedReportedOS.ID)
				inventory.InventoryPage = nil
				updatedIDs, err = manager.UpdateOsImagesInDB(t.Context(), failureSite.ID, inventory)
				require.NoError(t, err)
				assert.ElementsMatch(t, []uuid.UUID{failedReportedOS.ID, failedMissingOS.ID}, updatedIDs)
				for _, expected := range []struct {
					association *cdbm.OperatingSystemSiteAssociation
					status      string
					missing     bool
				}{
					{failedReportedAssociation, cdbm.OperatingSystemSiteAssociationStatusSynced, false},
					{failedMissingAssociation, cdbm.OperatingSystemSiteAssociationStatusError, true},
				} {
					stored, err := cdbm.NewOperatingSystemSiteAssociationDAO(dbSession).GetByID(t.Context(), nil, expected.association.ID, nil)
					require.NoError(t, err)
					assert.Equal(t, expected.status, stored.Status)
					assert.Equal(t, expected.missing, stored.IsMissingOnSite)
					details, _, err := cdbm.NewStatusDetailDAO(dbSession).GetAll(t.Context(), nil,
						cdbm.StatusDetailFilterInput{EntityIDs: []string{stored.ID.String()}}, paginator.PageInput{})
					require.NoError(t, err)
					require.Len(t, details, 1)
					assert.Equal(t, expected.status, details[0].Status)
				}
			},
		},
		{
			name:   "a ready image inventory read before deletion preserves the committed association status",
			fields: fields{dbSession: dbSession, siteClientPool: tSiteClientPool},
			args:   args{ctx: context.Background(), site: raceSite, osImageInventory: readyInventory(racingOS.ID)},
			afterRead: func(t *testing.T) {
				ctx := t.Context()
				err := cdb.WithTx(ctx, dbSession, func(tx *cdb.Tx) error {
					err := tx.TryAcquireAdvisoryLock(ctx, cdb.GetAdvisoryLockIDFromString(racingOS.ID.String()), nil)
					if err != nil {
						return err
					}
					_, err = cdbm.NewOperatingSystemDAO(dbSession).Update(ctx, tx, cdbm.OperatingSystemUpdateInput{
						OperatingSystemId: racingOS.ID, Status: cutil.GetPtr(cdbm.OperatingSystemStatusDeleting),
					})
					if err != nil {
						return err
					}
					_, err = cdbm.NewOperatingSystemSiteAssociationDAO(dbSession).Update(ctx, tx, cdbm.OperatingSystemSiteAssociationUpdateInput{
						OperatingSystemSiteAssociationID: racingAssociation.ID, Status: cutil.GetPtr(cdbm.OperatingSystemSiteAssociationStatusDeleting),
					})
					return err
				})
				require.NoError(t, err)
			},
			check: func(t *testing.T, _ *ManageOsImage, updatedIDs []uuid.UUID) {
				assert.NotContains(t, updatedIDs, racingOS.ID)
				ctx := context.Background()
				association, err := cdbm.NewOperatingSystemSiteAssociationDAO(dbSession).GetByID(ctx, nil, racingAssociation.ID, nil)
				require.NoError(t, err)
				assert.Equal(t, cdbm.OperatingSystemSiteAssociationStatusDeleting, association.Status)
				count, err := dbSession.DB.NewSelect().Model((*cdbm.StatusDetail)(nil)).
					Where("entity_id = ? AND status = ?", association.ID.String(), cdbm.OperatingSystemSiteAssociationStatusSynced).Count(ctx)
				require.NoError(t, err)
				assert.Zero(t, count)
			},
		},
		{
			name:   "a parent leaving Deleting after the scan preserves its association",
			fields: fields{dbSession: dbSession, siteClientPool: tSiteClientPool},
			args: args{ctx: context.Background(), site: statusSite, osImageInventory: &corev1.OsImageInventory{
				InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			}},
			afterRead: func(t *testing.T) {
				_, err := cdbm.NewOperatingSystemDAO(dbSession).Update(t.Context(), nil, cdbm.OperatingSystemUpdateInput{
					OperatingSystemId: changedParent.ID, Status: cutil.GetPtr(cdbm.OperatingSystemStatusReady),
				})
				require.NoError(t, err)
			},
			check: func(t *testing.T, _ *ManageOsImage, updatedIDs []uuid.UUID) {
				assert.Empty(t, updatedIDs)
				association, err := cdbm.NewOperatingSystemSiteAssociationDAO(dbSession).GetByID(t.Context(), nil, changedParentAssociation.ID, nil)
				require.NoError(t, err)
				assert.Equal(t, cdbm.OperatingSystemSiteAssociationStatusError, association.Status)
				parent, err := cdbm.NewOperatingSystemDAO(dbSession).GetByID(t.Context(), nil, changedParent.ID, nil)
				require.NoError(t, err)
				assert.Equal(t, cdbm.OperatingSystemStatusReady, parent.Status)
			},
		},
		{
			name:   "a reported Deleting image clears its missing flag on a partial inventory",
			fields: fields{dbSession: dbSession, siteClientPool: tSiteClientPool},
			args:   args{ctx: context.Background(), site: flagSite, osImageInventory: readyInventory(flagOS.ID)},
			check: func(t *testing.T, _ *ManageOsImage, updatedIDs []uuid.UUID) {
				assert.Empty(t, updatedIDs)
				association, err := cdbm.NewOperatingSystemSiteAssociationDAO(dbSession).GetByID(t.Context(), nil, flagAssociation.ID, nil)
				require.NoError(t, err)
				assert.Equal(t, cdbm.OperatingSystemSiteAssociationStatusDeleting, association.Status)
				assert.False(t, association.IsMissingOnSite)
				_, count, err := cdbm.NewStatusDetailDAO(dbSession).GetAll(t.Context(), nil,
					cdbm.StatusDetailFilterInput{EntityIDs: []string{association.ID.String()}}, paginator.PageInput{})
				require.NoError(t, err)
				assert.Zero(t, count)
			},
		},
		{
			name:   "image inventory leaves iPXE associations to their own reconciler",
			fields: fields{dbSession: dbSession, siteClientPool: tSiteClientPool},
			args: args{ctx: context.Background(), site: typeSite, osImageInventory: &corev1.OsImageInventory{
				InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			}},
			check: func(t *testing.T, _ *ManageOsImage, updatedIDs []uuid.UUID) {
				assert.Equal(t, []uuid.UUID{imgOS.ID}, updatedIDs)
				dao := cdbm.NewOperatingSystemSiteAssociationDAO(dbSession)
				image, err := dao.GetByID(t.Context(), nil, imgOssa.ID, nil)
				require.NoError(t, err)
				assert.Equal(t, cdbm.OperatingSystemSiteAssociationStatusError, image.Status)
				assert.True(t, image.IsMissingOnSite)
				ipxe, err := dao.GetByID(t.Context(), nil, ipxeOssa.ID, nil)
				require.NoError(t, err)
				assert.Equal(t, cdbm.OperatingSystemSiteAssociationStatusSynced, ipxe.Status)
				assert.False(t, ipxe.IsMissingOnSite)
			},
		},
		{
			name:   "a partial inventory preserves the Error association and complete inventories finalize the last Site",
			fields: fields{dbSession: dbSession, siteClientPool: tSiteClientPool},
			args: args{ctx: context.Background(), site: stuckSite, osImageInventory: &corev1.OsImageInventory{
				InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
				InventoryPage:   &corev1.InventoryPage{CurrentPage: 1, PageSize: 25},
			}},
			before: func(t *testing.T) {
				ctx := t.Context()
				manager := NewManageOsImage(dbSession, tSiteClientPool)
				_, err := manager.UpdateOsImagesInDB(ctx, stuckSite.ID, &corev1.OsImageInventory{
					InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
					InventoryPage:   &corev1.InventoryPage{CurrentPage: 1, TotalPages: 2, TotalItems: 2},
				})
				require.NoError(t, err)
				_, err = cdbm.NewOperatingSystemSiteAssociationDAO(dbSession).GetByID(ctx, nil, stuckAssociation.ID, nil)
				require.NoError(t, err, "a partial inventory cannot confirm the image is gone")

				// Hold only the parent row, as PATCH does. The next inventory after
				// this transaction ends must still be able to remove the association.
				tx, err := cdb.BeginTx(ctx, dbSession, nil)
				require.NoError(t, err)
				defer func() { _ = tx.Rollback() }()
				_, err = tx.GetBunTx().ExecContext(ctx, "SELECT id FROM operating_system WHERE id = ? FOR NO KEY UPDATE", stuckOS.ID)
				require.NoError(t, err)
				waitCtx, cancel := context.WithTimeout(ctx, 5*time.Second)
				defer cancel()
				_, err = manager.UpdateOsImagesInDB(waitCtx, stuckSite.ID, &corev1.OsImageInventory{InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS})
				require.NoError(t, err)
				require.NoError(t, waitCtx.Err(), "inventory must skip the locked parent")
				retained, err := cdbm.NewOperatingSystemSiteAssociationDAO(dbSession).GetByID(ctx, nil, stuckAssociation.ID, nil)
				require.NoError(t, err)
				require.Equal(t, cdbm.OperatingSystemSiteAssociationStatusError, retained.Status)
			},
			check: func(t *testing.T, manager *ManageOsImage, _ []uuid.UUID) {
				ctx := context.Background()
				_, err := cdbm.NewOperatingSystemSiteAssociationDAO(dbSession).GetByID(ctx, nil, stuckAssociation.ID, nil)
				assert.ErrorIs(t, err, cdb.ErrDoesNotExist)
				os, err := cdbm.NewOperatingSystemDAO(dbSession).GetByID(ctx, nil, stuckOS.ID, nil)
				require.NoError(t, err)
				assert.Equal(t, cdbm.OperatingSystemStatusDeleting, os.Status)
				_, err = cdbm.NewOperatingSystemSiteAssociationDAO(dbSession).GetByID(ctx, nil, otherAssociation.ID, nil)
				require.NoError(t, err, "the other Site must confirm its own inventory")
				_, err = manager.UpdateOsImagesInDB(ctx, raceSite.ID, &corev1.OsImageInventory{InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS})
				require.NoError(t, err)
				_, err = cdbm.NewOperatingSystemSiteAssociationDAO(dbSession).GetByID(ctx, nil, otherAssociation.ID, nil)
				assert.ErrorIs(t, err, cdb.ErrDoesNotExist)
				_, err = cdbm.NewOperatingSystemDAO(dbSession).GetByID(ctx, nil, stuckOS.ID, nil)
				assert.ErrorIs(t, err, cdb.ErrDoesNotExist)
			},
		},
		{
			name:           "deletion retries after OS lock contention",
			lockContention: true,
			fields:         fields{dbSession: dbSession, siteClientPool: tSiteClientPool, env: env},
			args:           args{ctx: context.Background(), site: st3, osImageInventory: &corev1.OsImageInventory{}},
		},
		{
			name:             "deletion retries after finalization failure",
			failFinalization: true,
			fields:           fields{dbSession: dbSession, siteClientPool: tSiteClientPool, env: env},
			args:             args{ctx: context.Background(), site: st4, osImageInventory: &corev1.OsImageInventory{}},
		},
		{
			name:   "recovers missing image Operating System and Site association",
			fields: fields{dbSession: dbSession, siteClientPool: tSiteClientPool, env: env},
			args:   args{ctx: context.Background(), site: st5, osImageInventory: recoveryInventory},
			check: func(t *testing.T, manager *ManageOsImage, updatedIDs []uuid.UUID) {
				assert.Contains(t, updatedIDs, recoveredID)

				osDAO := cdbm.NewOperatingSystemDAO(dbSession)
				recoveredOS, err := osDAO.GetByID(context.Background(), nil, recoveredID, nil)
				require.NoError(t, err)
				assert.Equal(t, recoveredName, recoveredOS.Name)
				assert.Equal(t, tn.ID, *recoveredOS.TenantID)
				assert.Equal(t, cdbm.OperatingSystemTypeImage, recoveredOS.Type)
				assert.Equal(t, recoveryInventory.OsImages[0].Attributes.SourceUrl, *recoveredOS.ImageURL)
				assert.Equal(t, recoveryInventory.OsImages[0].Attributes.Digest, *recoveredOS.ImageSHA)
				assert.Equal(t, authType, *recoveredOS.ImageAuthType)
				assert.Equal(t, authToken, *recoveredOS.ImageAuthToken)
				assert.Equal(t, rootFsID, *recoveredOS.RootFsID)
				assert.Equal(t, rootFsLabel, *recoveredOS.RootFsLabel)
				assert.Equal(t, bootDisk, *recoveredOS.ImageDisk)
				assert.True(t, recoveredOS.EnableBlockStorage)

				ossaDAO := cdbm.NewOperatingSystemSiteAssociationDAO(dbSession)
				recoveredAssociation, err := ossaDAO.GetByOperatingSystemIDAndSiteID(context.Background(), nil, recoveredID, st5.ID, nil)
				require.NoError(t, err)
				assert.Equal(t, cdbm.OperatingSystemSiteAssociationStatusSynced, recoveredAssociation.Status)
				assert.False(t, recoveredAssociation.IsMissingOnSite)
				assert.NotNil(t, recoveredAssociation.Version)

				require.NoError(t, manager.UpdateOperatingSystemStatusInDB(context.Background(), recoveredID))
				recoveredOS, err = osDAO.GetByID(context.Background(), nil, recoveredID, nil)
				require.NoError(t, err)
				assert.Equal(t, cdbm.OperatingSystemStatusReady, recoveredOS.Status)
				statusDetails, _, err := cdbm.NewStatusDetailDAO(dbSession).GetAll(context.Background(), nil, cdbm.StatusDetailFilterInput{
					EntityIDs: []string{recoveredID.String(), recoveredAssociation.ID.String()},
				}, paginator.PageInput{Limit: cutil.GetPtr(paginator.TotalLimit)})
				require.NoError(t, err)
				statusEntities := map[string]bool{}
				for _, detail := range statusDetails {
					statusEntities[detail.EntityID] = true
				}
				assert.True(t, statusEntities[recoveredID.String()])
				assert.True(t, statusEntities[recoveredAssociation.ID.String()])

				_, err = manager.UpdateOsImagesInDB(context.Background(), st5.ID, recoveryInventory)
				require.NoError(t, err)
				associations, count, err := ossaDAO.GetAll(context.Background(), nil, cdbm.OperatingSystemSiteAssociationFilterInput{
					OperatingSystemIDs: []uuid.UUID{recoveredID},
					SiteIDs:            []uuid.UUID{st5.ID},
				}, paginator.PageInput{Limit: cutil.GetPtr(paginator.TotalLimit)}, nil)
				require.NoError(t, err)
				assert.Equal(t, 1, count)
				assert.Len(t, associations, 1)
			},
		},
		{
			name:   "maps a recovered failed image to Error",
			fields: fields{dbSession: dbSession, siteClientPool: tSiteClientPool, env: env},
			args:   args{ctx: context.Background(), site: st6, osImageInventory: failedRecoveryInventory},
			check: func(t *testing.T, manager *ManageOsImage, updatedIDs []uuid.UUID) {
				assert.Contains(t, updatedIDs, failedRecoveredID)

				association, err := cdbm.NewOperatingSystemSiteAssociationDAO(dbSession).GetByOperatingSystemIDAndSiteID(context.Background(), nil, failedRecoveredID, st6.ID, nil)
				require.NoError(t, err)
				assert.Equal(t, cdbm.OperatingSystemSiteAssociationStatusError, association.Status)

				require.NoError(t, manager.UpdateOperatingSystemStatusInDB(context.Background(), failedRecoveredID))
				recoveredOS, err := cdbm.NewOperatingSystemDAO(dbSession).GetByID(context.Background(), nil, failedRecoveredID, nil)
				require.NoError(t, err)
				assert.Equal(t, cdbm.OperatingSystemStatusError, recoveredOS.Status)
			},
		},
		{
			name:   "restores a deleted Operating System when its active Site association survives",
			fields: fields{dbSession: dbSession, siteClientPool: tSiteClientPool, env: env},
			args:   args{ctx: context.Background(), site: st7, osImageInventory: deletedParentInventory},
			check: func(t *testing.T, _ *ManageOsImage, updatedIDs []uuid.UUID) {
				assert.Contains(t, updatedIDs, deletedParentOS.ID)

				restoredOS, err := cdbm.NewOperatingSystemDAO(dbSession).GetByID(context.Background(), nil, deletedParentOS.ID, nil)
				require.NoError(t, err)
				assert.Nil(t, restoredOS.Deleted)
				assert.Equal(t, deletedParentName, restoredOS.Name)
				assert.Equal(t, cdbm.OperatingSystemStatusSyncing, restoredOS.Status)

				association, err := cdbm.NewOperatingSystemSiteAssociationDAO(dbSession).GetByID(context.Background(), nil, survivingAssociation.ID, nil)
				require.NoError(t, err)
				assert.Equal(t, survivingAssociation.ID, association.ID)
				assert.Equal(t, cdbm.OperatingSystemSiteAssociationStatusSynced, association.Status)
				assert.False(t, association.IsMissingOnSite)
			},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mv := ManageOsImage{
				dbSession:      tt.fields.dbSession,
				siteClientPool: tSiteClientPool,
			}

			mtc := &tmocks.Client{}
			mv.siteClientPool.IDClientMap[tt.args.site.ID.String()] = mtc

			ossaDAO := cdbm.NewOperatingSystemSiteAssociationDAO(dbSession)
			osDAO := cdbm.NewOperatingSystemDAO(dbSession)
			var deletingOS *cdbm.OperatingSystem
			var updatedIDs []uuid.UUID
			var err error
			if tt.lockContention || tt.failFinalization {
				deletingOS = util.TestBuildImageOperatingSystem(t, dbSession, &ip.ID, &tn.ID, uuid.NewString(), tnOrg, nil, cdbm.OperatingSystemStatusDeleting)
				association := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, deletingOS.ID, tt.args.site.ID, cdbm.OperatingSystemSiteAssociationStatusDeleting, "delete-version", false)
				tt.args.deletedoss = []uuid.UUID{deletingOS.ID}

				var releaseFailure func()
				if tt.lockContention {
					tx, err := cdb.BeginTx(tt.args.ctx, dbSession, nil)
					require.NoError(t, err)
					defer func() { _ = tx.Rollback() }()
					require.NoError(t, tx.TryAcquireAdvisoryLock(tt.args.ctx, cdb.GetAdvisoryLockIDFromString(deletingOS.ID.String()), nil))
					releaseFailure = func() { require.NoError(t, tx.Commit()) }
				} else {
					// Fail finalization after the association delete to verify both writes roll back.
					const cleanup = `DROP TRIGGER IF EXISTS test_fail_os_deletion ON operating_system;
DROP FUNCTION IF EXISTS test_fail_os_deletion()`
					releaseFailure = func() {
						_, err := dbSession.DB.ExecContext(tt.args.ctx, cleanup)
						require.NoError(t, err)
					}
					t.Cleanup(releaseFailure)
					_, err := dbSession.DB.ExecContext(tt.args.ctx, `CREATE FUNCTION test_fail_os_deletion() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'injected OS deletion failure';
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER test_fail_os_deletion BEFORE UPDATE OF deleted ON operating_system
FOR EACH ROW EXECUTE FUNCTION test_fail_os_deletion()`)
					require.NoError(t, err)
				}

				_, err = mv.UpdateOsImagesInDB(tt.args.ctx, tt.args.site.ID, tt.args.osImageInventory)
				require.NoError(t, err)
				storedAssociation, err := ossaDAO.GetByID(tt.args.ctx, nil, association.ID, nil)
				require.NoError(t, err)
				require.Equal(t, cdbm.OperatingSystemSiteAssociationStatusDeleting, storedAssociation.Status)
				storedOS, err := osDAO.GetByID(tt.args.ctx, nil, deletingOS.ID, nil)
				require.NoError(t, err)
				require.Equal(t, cdbm.OperatingSystemStatusDeleting, storedOS.Status)
				releaseFailure()
			}

			if tt.before != nil {
				tt.before(t)
			}
			if tt.afterRead != nil {
				var once sync.Once
				called := false
				tt.args.ctx = context.WithValue(tt.args.ctx, imageInventoryReadHook{}, func() {
					once.Do(func() {
						called = true
						tt.afterRead(t)
					})
				})
				t.Cleanup(func() { assert.True(t, called, "inventory must scan associations before the competing write") })
			}
			updatedIDs, err = mv.UpdateOsImagesInDB(tt.args.ctx, tt.args.site.ID, tt.args.osImageInventory)
			assert.NoError(t, err)
			if deletingOS != nil {
				_, err = osDAO.GetByID(tt.args.ctx, nil, deletingOS.ID, nil)
				require.ErrorIs(t, err, cdb.ErrDoesNotExist)
			}
			if tt.args.readyoss != nil {
				readyossa, _, err := ossaDAO.GetAll(
					tt.args.ctx,
					nil,
					cdbm.OperatingSystemSiteAssociationFilterInput{
						OperatingSystemIDs: tt.args.readyoss,
						SiteIDs:            []uuid.UUID{tt.args.site.ID},
					},
					paginator.PageInput{},
					nil,
				)
				require.NoError(t, err)
				require.Len(t, readyossa, len(tt.args.readyoss))
				for _, ossa := range readyossa {
					assert.Equal(t, ossa.Status, cdbm.OperatingSystemSiteAssociationStatusSynced)
				}
			}

			if tt.args.deletedoss != nil {
				deleteossa, _, err := ossaDAO.GetAll(
					tt.args.ctx,
					nil,
					cdbm.OperatingSystemSiteAssociationFilterInput{
						OperatingSystemIDs: tt.args.deletedoss,
						SiteIDs:            []uuid.UUID{tt.args.site.ID},
					},
					paginator.PageInput{},
					nil,
				)
				assert.Nil(t, err)
				assert.Equal(t, len(deleteossa), 0)
			}

			if tt.args.erroross != nil {
				errorossa, _, err := ossaDAO.GetAll(
					tt.args.ctx,
					nil,
					cdbm.OperatingSystemSiteAssociationFilterInput{
						OperatingSystemIDs: tt.args.erroross,
						SiteIDs:            []uuid.UUID{tt.args.site.ID},
					},
					paginator.PageInput{},
					nil,
				)
				require.NoError(t, err)
				require.Len(t, errorossa, len(tt.args.erroross))
				for _, ossa := range errorossa {
					assert.Equal(t, ossa.Status, cdbm.OperatingSystemSiteAssociationStatusError)
				}
			}
			if tt.check != nil {
				tt.check(t, &mv, updatedIDs)
			}
		})
	}
}

func TestManageOsImage_createOrUpdateOperatingSystemFromSite(t *testing.T) {
	ctx := context.Background()
	dbSession := util.TestInitDB(t)
	defer dbSession.Close()
	util.TestSetupSchema(t, dbSession)

	providerUser := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{"recovery-provider"}, []string{"FORGE_PROVIDER_ADMIN"})
	provider := util.TestBuildInfrastructureProvider(t, dbSession, "recovery-provider", "recovery-provider", providerUser)
	tenantUser := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{"recovery-tenant"}, []string{"FORGE_TENANT_ADMIN"})
	tenant := util.TestBuildTenant(t, dbSession, "recovery-tenant", "recovery-tenant", nil, tenantUser)
	siteA := util.TestBuildSite(t, dbSession, provider, "recovery-site-a", cdbm.SiteStatusRegistered, nil, providerUser)
	siteB := util.TestBuildSite(t, dbSession, provider, "recovery-site-b", cdbm.SiteStatusRegistered, nil, providerUser)
	siteC := util.TestBuildSite(t, dbSession, provider, "recovery-site-c", cdbm.SiteStatusRegistered, nil, providerUser)
	noAccessSite := util.TestBuildSite(t, dbSession, provider, "recovery-no-access", cdbm.SiteStatusRegistered, nil, providerUser)
	for _, site := range []*cdbm.Site{siteA, siteB, siteC} {
		require.NotNil(t, util.TestBuildTenantSiteAssociation(t, dbSession, tenant.Org, tenant.ID, site.ID, tenantUser.ID))
		require.NotNil(t, util.TestBuildAllocation(t, dbSession, provider, tenant, site, "image-os-recovery-"+site.Name))
	}

	manager := ManageOsImage{dbSession: dbSession, siteClientPool: util.TestTemporalSiteClientPool(t)}
	osDAO := cdbm.NewOperatingSystemDAO(dbSession)
	ossaDAO := cdbm.NewOperatingSystemSiteAssociationDAO(dbSession)

	reportedImage := func(id uuid.UUID, name, org string) *corev1.OsImage {
		return &corev1.OsImage{
			Attributes: &corev1.OsImageAttributes{
				Id:                   &corev1.UUID{Value: id.String()},
				SourceUrl:            "https://example.invalid/" + id.String(),
				Digest:               "sha256:" + id.String(),
				TenantOrganizationId: org,
				Name:                 &name,
			},
			Status: corev1.OsImageStatus_ImageReady,
		}
	}

	var staleAssociationID uuid.UUID
	tests := []struct {
		name  string
		setup func(*testing.T) (*cdbm.Site, *corev1.OsImage)
		check func(*testing.T, *cdbm.Site, *corev1.OsImage, *cdbm.OperatingSystemSiteAssociation, error)
	}{
		{
			name: "creates missing Site association for existing Image OS",
			setup: func(t *testing.T) (*cdbm.Site, *corev1.OsImage) {
				os := util.TestBuildImageOperatingSystem(t, dbSession, &provider.ID, &tenant.ID, "existing-image-os", tenant.Org, nil, cdbm.OperatingSystemStatusReady)
				return siteA, reportedImage(os.ID, os.Name, tenant.Org)
			},
			check: func(t *testing.T, site *cdbm.Site, image *corev1.OsImage, association *cdbm.OperatingSystemSiteAssociation, err error) {
				require.NoError(t, err)
				require.NotNil(t, association)
				assert.Equal(t, uuid.MustParse(image.GetAttributes().GetId().GetValue()), association.OperatingSystemID)
				assert.Equal(t, site.ID, association.SiteID)
				assert.Equal(t, cdbm.OperatingSystemSiteAssociationStatusSyncing, association.Status)
				assert.NotNil(t, association.Version)
			},
		},
		{
			name: "restores stale soft-deleted OS and Site association",
			setup: func(t *testing.T) (*cdbm.Site, *corev1.OsImage) {
				os := util.TestBuildImageOperatingSystem(t, dbSession, &provider.ID, &tenant.ID, "deleted-image-os", tenant.Org, nil, cdbm.OperatingSystemStatusDeleting)
				association := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, os.ID, siteB.ID, cdbm.OperatingSystemSiteAssociationStatusDeleting, "deleted-version", true)
				staleAssociationID = association.ID
				require.NoError(t, ossaDAO.Delete(ctx, nil, association.ID))
				require.NoError(t, osDAO.Delete(ctx, nil, os.ID))
				util.TestInventoryAgeDeletedTimestamp(ctx, t, dbSession, &cdbm.OperatingSystem{}, os.ID)
				util.TestInventoryAgeDeletedTimestamp(ctx, t, dbSession, &cdbm.OperatingSystemSiteAssociation{}, association.ID)
				return siteB, reportedImage(os.ID, "restored-image-os", tenant.Org)
			},
			check: func(t *testing.T, _ *cdbm.Site, image *corev1.OsImage, association *cdbm.OperatingSystemSiteAssociation, err error) {
				require.NoError(t, err)
				require.NotNil(t, association)
				assert.Equal(t, staleAssociationID, association.ID)
				assert.Nil(t, association.Deleted)
				assert.False(t, association.IsMissingOnSite)
				assert.Equal(t, cdbm.OperatingSystemSiteAssociationStatusSyncing, association.Status)

				osID := uuid.MustParse(image.GetAttributes().GetId().GetValue())
				restoredOS, getErr := osDAO.GetByID(ctx, nil, osID, nil)
				require.NoError(t, getErr)
				assert.Nil(t, restoredOS.Deleted)
				assert.Equal(t, image.GetAttributes().GetName(), restoredOS.Name)
				assert.Equal(t, cdbm.OperatingSystemStatusSyncing, restoredOS.Status)
				assert.Equal(t, image.GetAttributes().GetSourceUrl(), *restoredOS.ImageURL)
			},
		},
		{
			name: "defers a recent soft-delete",
			setup: func(t *testing.T) (*cdbm.Site, *corev1.OsImage) {
				os := util.TestBuildImageOperatingSystem(t, dbSession, &provider.ID, &tenant.ID, "recently-deleted-image-os", tenant.Org, nil, cdbm.OperatingSystemStatusDeleting)
				association := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, os.ID, siteC.ID, cdbm.OperatingSystemSiteAssociationStatusDeleting, "recent-version", false)
				require.NoError(t, ossaDAO.Delete(ctx, nil, association.ID))
				require.NoError(t, osDAO.Delete(ctx, nil, os.ID))
				return siteC, reportedImage(os.ID, os.Name, tenant.Org)
			},
			check: func(t *testing.T, _ *cdbm.Site, image *corev1.OsImage, association *cdbm.OperatingSystemSiteAssociation, err error) {
				require.NoError(t, err)
				assert.Nil(t, association)
				deletedOS, _, getErr := osDAO.GetAll(ctx, nil, cdbm.OperatingSystemFilterInput{
					OperatingSystemIds: []uuid.UUID{uuid.MustParse(image.GetAttributes().GetId().GetValue())},
					IncludeDeleted:     true,
				}, paginator.PageInput{Limit: cutil.GetPtr(1)}, nil)
				require.NoError(t, getErr)
				require.Len(t, deletedOS, 1)
				assert.NotNil(t, deletedOS[0].Deleted)
			},
		},
		{
			name: "skips unknown Tenant",
			setup: func(t *testing.T) (*cdbm.Site, *corev1.OsImage) {
				return siteA, reportedImage(uuid.New(), "unknown-tenant-image", "unknown-tenant")
			},
			check: func(t *testing.T, _ *cdbm.Site, image *corev1.OsImage, association *cdbm.OperatingSystemSiteAssociation, err error) {
				require.NoError(t, err)
				assert.Nil(t, association)
				_, getErr := osDAO.GetByID(ctx, nil, uuid.MustParse(image.GetAttributes().GetId().GetValue()), nil)
				assert.ErrorIs(t, getErr, cdb.ErrDoesNotExist)
			},
		},
		{
			name: "recovers without Tenant Site access",
			setup: func(t *testing.T) (*cdbm.Site, *corev1.OsImage) {
				return noAccessSite, reportedImage(uuid.New(), "no-access-image", tenant.Org)
			},
			check: func(t *testing.T, site *cdbm.Site, image *corev1.OsImage, association *cdbm.OperatingSystemSiteAssociation, err error) {
				require.NoError(t, err)
				require.NotNil(t, association)
				osID := uuid.MustParse(image.GetAttributes().GetId().GetValue())
				assert.Equal(t, osID, association.OperatingSystemID)
				assert.Equal(t, site.ID, association.SiteID)
				_, getErr := osDAO.GetByID(ctx, nil, osID, nil)
				require.NoError(t, getErr)
			},
		},
		{
			name: "uses a unique recovered name when the reported name conflicts",
			setup: func(t *testing.T) (*cdbm.Site, *corev1.OsImage) {
				const sharedName = "duplicate-image-name"
				util.TestBuildImageOperatingSystem(t, dbSession, &provider.ID, &tenant.ID, sharedName, tenant.Org, nil, cdbm.OperatingSystemStatusReady)
				return siteA, reportedImage(uuid.New(), sharedName, tenant.Org)
			},
			check: func(t *testing.T, _ *cdbm.Site, image *corev1.OsImage, association *cdbm.OperatingSystemSiteAssociation, err error) {
				require.NoError(t, err)
				require.NotNil(t, association)
				osID := uuid.MustParse(image.GetAttributes().GetId().GetValue())
				recoveredOS, getErr := osDAO.GetByID(ctx, nil, osID, nil)
				require.NoError(t, getErr)
				assert.NotEqual(t, image.GetAttributes().GetName(), recoveredOS.Name)
				assert.Contains(t, recoveredOS.Name, "recovered-"+osID.String()[:8])
			},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			site, image := tc.setup(t)
			association, err := manager.createOrUpdateOperatingSystemFromSite(ctx, site, image)
			tc.check(t, site, image, association, err)
		})
	}
}

type osStatusDeletionRaceKey struct{}

type osStatusDeletionRaceHook struct {
	ready  chan struct{}
	resume chan struct{}
	once   sync.Once
}

func (h *osStatusDeletionRaceHook) BeforeQuery(ctx context.Context, event *bun.QueryEvent) context.Context {
	if ctx.Value(osStatusDeletionRaceKey{}) == true && (strings.Contains(event.Query, "pg_try_advisory_xact_lock") || strings.HasPrefix(event.Query, `UPDATE "operating_system"`)) {
		h.once.Do(func() {
			close(h.ready)
			select {
			case <-h.resume:
			case <-ctx.Done():
			}
		})
	}
	return ctx
}

func (*osStatusDeletionRaceHook) AfterQuery(context.Context, *bun.QueryEvent) {}

func TestManageOsImage_UpdateOperatingSystemStatusInDB(t *testing.T) {
	dbSession := util.TestInitDB(t)
	defer dbSession.Close()

	util.TestSetupSchema(t, dbSession)

	ipOrg := "test-provider-org"
	ipRoles := []string{"FORGE_PROVIDER_ADMIN"}

	ipu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg}, ipRoles)
	ip := util.TestBuildInfrastructureProvider(t, dbSession, "test-provider", ipOrg, ipu)

	tnOrg := "test-tenant-org"
	tnRoles := []string{"FORGE_TENANT_ADMIN"}

	tnu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{tnOrg}, tnRoles)

	tn := util.TestBuildTenant(t, dbSession, "test-tenant", tnOrg, nil, tnu)
	assert.NotNil(t, tn)

	st1 := util.TestBuildSite(t, dbSession, ip, "test-site-1", cdbm.SiteStatusRegistered, nil, ipu)
	assert.NotNil(t, st1)

	st2 := util.TestBuildSite(t, dbSession, ip, "test-site-2", cdbm.SiteStatusRegistered, nil, ipu)
	assert.NotNil(t, st2)

	// Build OsImage1
	os1 := util.TestBuildImageOperatingSystem(t, dbSession, &ip.ID, &tn.ID, "test-OsImage-1", tnOrg, nil, cdbm.OperatingSystemStatusSyncing)
	assert.NotNil(t, os1)

	// Build OperatingSystemSiteAssociation1
	ossa1 := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, os1.ID, st1.ID, cdbm.OperatingSystemSiteAssociationStatusSyncing, "12312312434233425", false)
	assert.NotNil(t, ossa1)

	// Build OsImage2
	os2 := util.TestBuildImageOperatingSystem(t, dbSession, &ip.ID, &tn.ID, "test-OsImage-2", tnOrg, nil, cdbm.OperatingSystemStatusError)
	assert.NotNil(t, os1)

	// Build OperatingSystemSiteAssociation2
	ossa2 := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, os2.ID, st2.ID, cdbm.OperatingSystemSiteAssociationStatusSynced, "12312312434awsdq212", false)
	assert.NotNil(t, ossa2)

	os3 := util.TestBuildImageOperatingSystem(t, dbSession, &ip.ID, &tn.ID, "test-concurrent-delete", tnOrg, nil, cdbm.OperatingSystemStatusSyncing)
	ossa3 := util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, os3.ID, st1.ID, cdbm.OperatingSystemSiteAssociationStatusSynced, "delete-version", false)

	tSiteClientPool := util.TestTemporalSiteClientPool(t)
	assert.NotNil(t, tSiteClientPool)

	temporalsuit := testsuite.WorkflowTestSuite{}
	env := temporalsuit.NewTestWorkflowEnvironment()

	type fields struct {
		dbSession      *cdb.Session
		siteClientPool *sc.ClientPool
		env            *testsuite.TestWorkflowEnvironment
	}

	type args struct {
		ctx   context.Context
		ossas *cdbm.OperatingSystemSiteAssociation
		os    *cdbm.OperatingSystem
		site  *cdbm.Site
	}

	tests := []struct {
		name         string
		deletionRace bool
		fields       fields
		args         args
	}{
		{
			name: "test update os status syncing when os site association still syncing",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:   context.Background(),
				ossas: ossa1,
				os:    os1,
				site:  st1,
			},
		},
		{
			name: "test update os status ready when os site association synced",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:   context.Background(),
				ossas: ossa2,
				os:    os2,
				site:  st2,
			},
		},
		{
			name:         "concurrent deletion is preserved and finishes after the last association is removed",
			deletionRace: true,
			fields:       fields{dbSession: dbSession, siteClientPool: tSiteClientPool, env: env},
			args:         args{ctx: context.WithValue(context.Background(), osStatusDeletionRaceKey{}, true), ossas: ossa3, os: os3, site: st1},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mv := ManageOsImage{
				dbSession:      tt.fields.dbSession,
				siteClientPool: tSiteClientPool,
			}

			mtc := &tmocks.Client{}
			mv.siteClientPool.IDClientMap[tt.args.site.ID.String()] = mtc

			osDAO := cdbm.NewOperatingSystemDAO(dbSession)
			if tt.deletionRace {
				raceCtx, cancel := context.WithTimeout(tt.args.ctx, 10*time.Second)
				defer cancel()
				hook := &osStatusDeletionRaceHook{ready: make(chan struct{}), resume: make(chan struct{})}
				dbSession.DB.AddQueryHook(hook)
				tx, err := cdb.BeginTx(context.Background(), dbSession, nil)
				require.NoError(t, err)
				defer func() { _ = tx.Rollback() }()
				err = tx.TryAcquireAdvisoryLock(context.Background(), cdb.GetAdvisoryLockIDFromString(tt.args.os.ID.String()), nil)
				require.NoError(t, err)
				_, err = osDAO.Update(context.Background(), tx, cdbm.OperatingSystemUpdateInput{OperatingSystemId: tt.args.os.ID, Status: cutil.GetPtr(cdbm.OperatingSystemStatusDeleting)})
				require.NoError(t, err)
				ossaDAO := cdbm.NewOperatingSystemSiteAssociationDAO(dbSession)
				_, err = ossaDAO.Update(context.Background(), tx, cdbm.OperatingSystemSiteAssociationUpdateInput{OperatingSystemSiteAssociationID: tt.args.ossas.ID, Status: cutil.GetPtr(cdbm.OperatingSystemSiteAssociationStatusDeleting)})
				require.NoError(t, err)
				result := make(chan error, 1)
				go func() { result <- mv.UpdateOperatingSystemStatusInDB(raceCtx, tt.args.os.ID) }()
				select {
				case <-hook.ready:
				case <-raceCtx.Done():
					t.Fatal("status activity did not reach its lock or status write")
				}
				require.NoError(t, tx.Commit())
				close(hook.resume)
				select {
				case err = <-result:
					require.NoError(t, err)
				case <-raceCtx.Done():
					t.Fatal("status activity did not finish after the delete committed")
				}
				stored, err := osDAO.GetByID(context.Background(), nil, tt.args.os.ID, nil)
				require.NoError(t, err)
				require.Equal(t, cdbm.OperatingSystemStatusDeleting, stored.Status)
				var readyDetails int
				err = dbSession.DB.NewSelect().Model((*cdbm.StatusDetail)(nil)).ColumnExpr("count(*)").Where("entity_id = ? AND status = ?", tt.args.os.ID.String(), cdbm.OperatingSystemStatusReady).Scan(context.Background(), &readyDetails)
				require.NoError(t, err)
				require.Zero(t, readyDetails, "no stale readiness audit entry should be written")
				require.NoError(t, ossaDAO.Delete(context.Background(), nil, tt.args.ossas.ID))
				require.NoError(t, mv.UpdateOperatingSystemStatusInDB(context.Background(), tt.args.os.ID))
				_, err = osDAO.GetByID(context.Background(), nil, tt.args.os.ID, nil)
				require.ErrorIs(t, err, cdb.ErrDoesNotExist)
				return
			}
			err := mv.UpdateOperatingSystemStatusInDB(tt.args.ctx, tt.args.os.ID)
			assert.NoError(t, err)

			uos, err := osDAO.GetByID(context.Background(), nil, tt.args.os.ID, nil)
			assert.Nil(t, err)

			if tt.args.ossas.Status == cdbm.OperatingSystemSiteAssociationStatusSyncing {
				assert.Equal(t, uos.Status, cdbm.OperatingSystemStatusSyncing)
			}

			if tt.args.ossas.Status == cdbm.OperatingSystemSiteAssociationStatusError {
				assert.Equal(t, uos.Status, cdbm.OperatingSystemStatusError)
			}

			if tt.args.ossas.Status == cdbm.OperatingSystemSiteAssociationStatusSynced {
				assert.Equal(t, uos.Status, cdbm.OperatingSystemStatusReady)
			}

		})
	}
}

// backdateOssaCreated ages a Site association past the staleness threshold. The create input
// carries no creation time, so a freshly created association would otherwise defer deletion.
func backdateOssaCreated(ctx context.Context, t *testing.T, dbSession *cdb.Session, osID uuid.UUID, age time.Duration) {
	t.Helper()

	result, err := dbSession.DB.NewUpdate().
		Model((*cdbm.OperatingSystemSiteAssociation)(nil)).
		Set("created = ?", time.Now().Add(-age)).
		Where("operating_system_id = ?", osID).
		Exec(ctx)
	require.NoError(t, err)
	count, err := result.RowsAffected()
	require.NoError(t, err)
	require.Positive(t, count)
}

// TestManageOsImage_UpdateOperatingSystemsInDB exercises the Operating System
// inventory reconciliation performed for iPXE / Templated iPXE Operating Systems
// pushed from nico-core: creation of provider- or tenant-owned single-site records
// according to tenant_organization_id, skipping of Templated iPXE records whose
// template is not available at the Site, and deletion-by-absence of single-site
// records no longer reported by the Site.
//
// The suite uses a distinct Infrastructure Provider (and Site) per scenario so
// the per-Site deletion reconciliation of one scenario cannot affect the records
// created by another.
func TestManageOsImage_UpdateOperatingSystemsInDB(t *testing.T) {
	dbSession := util.TestInitDB(t)
	defer dbSession.Close()

	util.TestSetupSchema(t, dbSession)

	ctx := context.Background()

	ipOrg := "test-provider-org"
	ipRoles := []string{"FORGE_PROVIDER_ADMIN"}
	ipu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg}, ipRoles)

	osDAO := cdbm.NewOperatingSystemDAO(dbSession)
	ossaDAO := cdbm.NewOperatingSystemSiteAssociationDAO(dbSession)
	templateDAO := cdbm.NewIpxeTemplateDAO(dbSession)
	itsaDAO := cdbm.NewIpxeTemplateSiteAssociationDAO(dbSession)

	newManageOsImage := func() ManageOsImage {
		return ManageOsImage{dbSession: dbSession, siteClientPool: util.TestTemporalSiteClientPool(t)}
	}

	t.Run("creates provider-owned single-site Templated iPXE OS reported by Site", func(t *testing.T) {
		ip := util.TestBuildInfrastructureProvider(t, dbSession, "provider-create", "provider-create-org", ipu)
		st := util.TestBuildSite(t, dbSession, ip, "site-create", cdbm.SiteStatusRegistered, nil, ipu)

		tmpl, err := templateDAO.Create(ctx, nil, cdbm.IpxeTemplateCreateInput{
			ID:         uuid.New(),
			Name:       "tmpl-create",
			Template:   "#!ipxe\n",
			Visibility: "Public",
		})
		require.NoError(t, err)
		_, err = itsaDAO.Create(ctx, nil, cdbm.IpxeTemplateSiteAssociationCreateInput{IpxeTemplateID: tmpl.ID, SiteID: st.ID})
		require.NoError(t, err)

		osID := uuid.New()
		inventory := &corev1.OperatingSystemInventory{
			InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			OperatingSystems: []*corev1.OperatingSystem{
				{
					Id:             &corev1.OperatingSystemId{Value: osID.String()},
					Name:           "reported-templated-os",
					Type:           corev1.OperatingSystemType_OS_TYPE_TEMPLATED_IPXE,
					Status:         corev1.TenantState_READY,
					IsActive:       true,
					IpxeTemplateId: &corev1.IpxeTemplateId{Value: tmpl.ID.String()},
					Updated:        time.Now().Format(time.RFC3339),
				},
			},
			Timestamp: timestamppb.Now(),
		}

		err = newManageOsImage().UpdateOperatingSystemsInDB(ctx, st.ID, inventory)
		require.NoError(t, err)

		created, err := osDAO.GetByID(ctx, nil, osID, nil)
		require.NoError(t, err)
		require.NotNil(t, created)
		assert.Equal(t, cdbm.OperatingSystemTypeTemplatedIPXE, created.Type)
		require.NotNil(t, created.InfrastructureProviderID)
		assert.Equal(t, ip.ID, *created.InfrastructureProviderID)
		assert.Nil(t, created.TenantID, "an OS reported without a tenant_organization_id is provider-owned, not tenant-owned")
		assert.Equal(t, cdbm.OperatingSystemStatusReady, created.Status)

		ossa, err := ossaDAO.GetByOperatingSystemIDAndSiteID(ctx, nil, osID, st.ID, nil)
		require.NoError(t, err)
		require.NotNil(t, ossa)
		assert.Equal(t, cdbm.OperatingSystemSiteAssociationStatusSynced, ossa.Status)
	})

	t.Run("skips Templated iPXE OS whose template is not available at Site", func(t *testing.T) {
		ip := util.TestBuildInfrastructureProvider(t, dbSession, "provider-skip", "provider-skip-org", ipu)
		st := util.TestBuildSite(t, dbSession, ip, "site-skip", cdbm.SiteStatusRegistered, nil, ipu)

		// Template exists but has no association with this Site.
		tmpl, err := templateDAO.Create(ctx, nil, cdbm.IpxeTemplateCreateInput{
			ID:         uuid.New(),
			Name:       "tmpl-skip",
			Template:   "#!ipxe\n",
			Visibility: "Public",
		})
		require.NoError(t, err)

		osID := uuid.New()
		inventory := &corev1.OperatingSystemInventory{
			InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			OperatingSystems: []*corev1.OperatingSystem{
				{
					Id:             &corev1.OperatingSystemId{Value: osID.String()},
					Name:           "reported-templated-os-skip",
					Type:           corev1.OperatingSystemType_OS_TYPE_TEMPLATED_IPXE,
					Status:         corev1.TenantState_READY,
					IsActive:       true,
					IpxeTemplateId: &corev1.IpxeTemplateId{Value: tmpl.ID.String()},
					Updated:        time.Now().Format(time.RFC3339),
				},
			},
			Timestamp: timestamppb.Now(),
		}

		err = newManageOsImage().UpdateOperatingSystemsInDB(ctx, st.ID, inventory)
		require.NoError(t, err)

		_, err = osDAO.GetByID(ctx, nil, osID, nil)
		assert.ErrorIs(t, err, cdb.ErrDoesNotExist, "OS should not be created when its template is not available at the Site")
	})

	t.Run("does not overwrite existing single-site Templated iPXE OS when reported template is unavailable at Site", func(t *testing.T) {
		ip := util.TestBuildInfrastructureProvider(t, dbSession, "provider-noverwrite", "provider-noverwrite-org", ipu)
		st := util.TestBuildSite(t, dbSession, ip, "site-noverwrite", cdbm.SiteStatusRegistered, nil, ipu)

		// Template associated with the Site (the current, valid reference).
		tmplA, err := templateDAO.Create(ctx, nil, cdbm.IpxeTemplateCreateInput{
			ID: uuid.New(), Name: "tmpl-noverwrite-a", Template: "#!ipxe\n", Visibility: "Public",
		})
		require.NoError(t, err)
		_, err = itsaDAO.Create(ctx, nil, cdbm.IpxeTemplateSiteAssociationCreateInput{IpxeTemplateID: tmplA.ID, SiteID: st.ID})
		require.NoError(t, err)

		// Template NOT associated with the Site (an unavailable reference).
		tmplB, err := templateDAO.Create(ctx, nil, cdbm.IpxeTemplateCreateInput{
			ID: uuid.New(), Name: "tmpl-noverwrite-b", Template: "#!ipxe\n", Visibility: "Public",
		})
		require.NoError(t, err)

		osID := uuid.New()
		_, err = osDAO.Create(ctx, nil, cdbm.OperatingSystemCreateInput{
			ID:                       osID,
			Name:                     "existing-templated-os",
			Org:                      st.Org,
			InfrastructureProviderID: &ip.ID,
			OsType:                   cdbm.OperatingSystemTypeTemplatedIPXE,
			IpxeTemplateId:           cutil.GetPtr(tmplA.ID.String()),
			Status:                   cdbm.OperatingSystemStatusReady,
			CreatedBy:                ipu.ID,
		})
		require.NoError(t, err)
		_, err = ossaDAO.Create(ctx, nil, cdbm.OperatingSystemSiteAssociationCreateInput{
			OperatingSystemID: osID, SiteID: st.ID, Status: cdbm.OperatingSystemSiteAssociationStatusSynced, CreatedBy: ipu.ID,
		})
		require.NoError(t, err)

		// Site reports the OS with a newer timestamp but referencing a template
		// that is not associated with the Site. The definition update must be
		// skipped so the existing (valid) template reference is preserved.
		inventory := &corev1.OperatingSystemInventory{
			InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			OperatingSystems: []*corev1.OperatingSystem{
				{
					Id:             &corev1.OperatingSystemId{Value: osID.String()},
					Name:           "renamed-should-not-apply",
					Type:           corev1.OperatingSystemType_OS_TYPE_TEMPLATED_IPXE,
					Status:         corev1.TenantState_READY,
					IsActive:       true,
					IpxeTemplateId: &corev1.IpxeTemplateId{Value: tmplB.ID.String()},
					Updated:        time.Now().Add(time.Hour).Format(time.RFC3339),
				},
			},
			Timestamp: timestamppb.Now(),
		}

		err = newManageOsImage().UpdateOperatingSystemsInDB(ctx, st.ID, inventory)
		require.NoError(t, err)

		unchanged, err := osDAO.GetByID(ctx, nil, osID, nil)
		require.NoError(t, err)
		require.NotNil(t, unchanged)
		assert.Equal(t, "existing-templated-os", unchanged.Name, "definition must not be overwritten with an unavailable template")
		require.NotNil(t, unchanged.IpxeTemplateId)
		assert.Equal(t, tmplA.ID.String(), *unchanged.IpxeTemplateId, "template reference must be preserved")
	})

	t.Run("skips timestamp-based update when reported Updated is invalid", func(t *testing.T) {
		// A missing/invalid Updated from the Site must not drive a definition update:
		// coreUpdated.After(...) stays false and, with no other reconciliation reason,
		// the existing definition is preserved (a warning is logged for visibility).
		ip := util.TestBuildInfrastructureProvider(t, dbSession, "provider-badts", "provider-badts-org", ipu)
		st := util.TestBuildSite(t, dbSession, ip, "site-badts", cdbm.SiteStatusRegistered, nil, ipu)

		osID := uuid.New()
		_, err := osDAO.Create(ctx, nil, cdbm.OperatingSystemCreateInput{
			ID:                       osID,
			Name:                     "existing-badts-os",
			Org:                      st.Org,
			InfrastructureProviderID: &ip.ID,
			OsType:                   cdbm.OperatingSystemTypeIPXE,
			IpxeScript:               cutil.GetPtr("#!ipxe\n"),
			Status:                   cdbm.OperatingSystemStatusReady,
			CreatedBy:                ipu.ID,
		})
		require.NoError(t, err)
		_, err = ossaDAO.Create(ctx, nil, cdbm.OperatingSystemSiteAssociationCreateInput{
			OperatingSystemID: osID, SiteID: st.ID, Status: cdbm.OperatingSystemSiteAssociationStatusSynced, CreatedBy: ipu.ID,
		})
		require.NoError(t, err)

		// Report the OS with a new name but an invalid Updated timestamp. The provider,
		// org and is_active already match, so no other reconciliation reason applies and
		// the rename must be ignored.
		inventory := &corev1.OperatingSystemInventory{
			InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			OperatingSystems: []*corev1.OperatingSystem{
				{
					Id:       &corev1.OperatingSystemId{Value: osID.String()},
					Name:     "renamed-should-not-apply",
					Type:     corev1.OperatingSystemType_OS_TYPE_IPXE,
					Status:   corev1.TenantState_READY,
					IsActive: true,
					Updated:  "not-a-timestamp",
				},
			},
			Timestamp: timestamppb.Now(),
		}

		err = newManageOsImage().UpdateOperatingSystemsInDB(ctx, st.ID, inventory)
		require.NoError(t, err)

		unchanged, err := osDAO.GetByID(ctx, nil, osID, nil)
		require.NoError(t, err)
		require.NotNil(t, unchanged)
		assert.Equal(t, "existing-badts-os", unchanged.Name, "invalid Updated must not drive a definition update")
	})

	t.Run("soft-deletes single-site iPXE OS absent from Site inventory", func(t *testing.T) {
		ip := util.TestBuildInfrastructureProvider(t, dbSession, "provider-delete", "provider-delete-org", ipu)
		st := util.TestBuildSite(t, dbSession, ip, "site-delete", cdbm.SiteStatusRegistered, nil, ipu)

		osID := uuid.New()
		_, err := osDAO.Create(ctx, nil, cdbm.OperatingSystemCreateInput{
			ID:                       osID,
			Name:                     "provider-owned-single-site-os",
			Org:                      st.Org,
			InfrastructureProviderID: &ip.ID,
			OsType:                   cdbm.OperatingSystemTypeIPXE,
			IpxeScript:               cutil.GetPtr("#!ipxe\n"),
			Status:                   cdbm.OperatingSystemStatusReady,
			CreatedBy:                ipu.ID,
		})
		require.NoError(t, err)
		_, err = ossaDAO.Create(ctx, nil, cdbm.OperatingSystemSiteAssociationCreateInput{
			OperatingSystemID: osID,
			SiteID:            st.ID,
			Status:            cdbm.OperatingSystemSiteAssociationStatusSynced,
			CreatedBy:         ipu.ID,
		})
		require.NoError(t, err)
		backdateOssaCreated(ctx, t, dbSession, osID, 2*cutil.DefaultInventoryReceiptInterval)

		// Empty inventory: the Site no longer reports the OS, so it must be soft-deleted.
		inventory := &corev1.OperatingSystemInventory{
			InventoryStatus:  corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			OperatingSystems: []*corev1.OperatingSystem{},
			Timestamp:        timestamppb.Now(),
		}

		err = newManageOsImage().UpdateOperatingSystemsInDB(ctx, st.ID, inventory)
		require.NoError(t, err)

		_, err = osDAO.GetByID(ctx, nil, osID, nil)
		assert.ErrorIs(t, err, cdb.ErrDoesNotExist, "single-site OS absent from Site inventory should be soft-deleted")
	})

	t.Run("does not soft-delete an iPXE OS associated to the Site more recently than the inventory interval", func(t *testing.T) {
		ip := util.TestBuildInfrastructureProvider(t, dbSession, "provider-fresh", "provider-fresh-org", ipu)
		st := util.TestBuildSite(t, dbSession, ip, "site-fresh", cdbm.SiteStatusRegistered, nil, ipu)

		osID := uuid.New()
		_, err := osDAO.Create(ctx, nil, cdbm.OperatingSystemCreateInput{
			ID:                       osID,
			Name:                     "freshly-associated-single-site-os",
			Org:                      st.Org,
			InfrastructureProviderID: &ip.ID,
			OsType:                   cdbm.OperatingSystemTypeIPXE,
			IpxeScript:               cutil.GetPtr("#!ipxe\n"),
			Status:                   cdbm.OperatingSystemStatusReady,
			CreatedBy:                ipu.ID,
		})
		require.NoError(t, err)

		// Left at its creation time, so the association is newer than the staleness threshold.
		_, err = ossaDAO.Create(ctx, nil, cdbm.OperatingSystemSiteAssociationCreateInput{
			OperatingSystemID: osID,
			SiteID:            st.ID,
			Status:            cdbm.OperatingSystemSiteAssociationStatusSynced,
			CreatedBy:         ipu.ID,
		})
		require.NoError(t, err)

		// The inventory was collected before the association existed, so it cannot report it.
		inventory := &corev1.OperatingSystemInventory{
			InventoryStatus:  corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			OperatingSystems: []*corev1.OperatingSystem{},
			Timestamp:        timestamppb.Now(),
		}

		err = newManageOsImage().UpdateOperatingSystemsInDB(ctx, st.ID, inventory)
		require.NoError(t, err)

		_, err = osDAO.GetByID(ctx, nil, osID, nil)
		require.NoError(t, err, "an OS associated to the Site within the inventory interval must survive")
	})

	t.Run("does not soft-delete an OS associated with a different Site", func(t *testing.T) {
		ip := util.TestBuildInfrastructureProvider(t, dbSession, "provider-multisite", "provider-multisite-org", ipu)
		stReporting := util.TestBuildSite(t, dbSession, ip, "site-reporting", cdbm.SiteStatusRegistered, nil, ipu)
		stOther := util.TestBuildSite(t, dbSession, ip, "site-other", cdbm.SiteStatusRegistered, nil, ipu)

		// An OS that lives at stOther (same provider), associated only with stOther.
		otherOSID := uuid.New()
		_, err := osDAO.Create(ctx, nil, cdbm.OperatingSystemCreateInput{
			ID:                       otherOSID,
			Name:                     "other-site-os",
			Org:                      stOther.Org,
			InfrastructureProviderID: &ip.ID,
			OsType:                   cdbm.OperatingSystemTypeIPXE,
			IpxeScript:               cutil.GetPtr("#!ipxe\n"),
			Status:                   cdbm.OperatingSystemStatusReady,
			CreatedBy:                ipu.ID,
		})
		require.NoError(t, err)
		_, err = ossaDAO.Create(ctx, nil, cdbm.OperatingSystemSiteAssociationCreateInput{
			OperatingSystemID: otherOSID,
			SiteID:            stOther.ID,
			Status:            cdbm.OperatingSystemSiteAssociationStatusSynced,
			CreatedBy:         ipu.ID,
		})
		require.NoError(t, err)

		// stReporting reports an empty inventory. Deletion reconciliation must be
		// scoped to stReporting and leave the OS that belongs to stOther intact.
		inventory := &corev1.OperatingSystemInventory{
			InventoryStatus:  corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			OperatingSystems: []*corev1.OperatingSystem{},
			Timestamp:        timestamppb.Now(),
		}

		err = newManageOsImage().UpdateOperatingSystemsInDB(ctx, stReporting.ID, inventory)
		require.NoError(t, err)

		survivor, err := osDAO.GetByID(ctx, nil, otherOSID, nil)
		require.NoError(t, err, "OS associated with a different Site must not be soft-deleted")
		require.NotNil(t, survivor)
	})

	t.Run("paged inventory only reconciles deletions on the final page using ItemIds", func(t *testing.T) {
		ip := util.TestBuildInfrastructureProvider(t, dbSession, "provider-paged", "provider-paged-org", ipu)
		st := util.TestBuildSite(t, dbSession, ip, "site-paged", cdbm.SiteStatusRegistered, nil, ipu)

		// Three provider-owned single-site iPXE OSes, each associated with the reporting Site.
		mkOS := func(name string) uuid.UUID {
			id := uuid.New()
			_, err := osDAO.Create(ctx, nil, cdbm.OperatingSystemCreateInput{
				ID:                       id,
				Name:                     name,
				Org:                      st.Org,
				InfrastructureProviderID: &ip.ID,
				OsType:                   cdbm.OperatingSystemTypeIPXE,
				IpxeScript:               cutil.GetPtr("#!ipxe\n"),
				Status:                   cdbm.OperatingSystemStatusReady,
				CreatedBy:                ipu.ID,
			})
			require.NoError(t, err)
			_, err = ossaDAO.Create(ctx, nil, cdbm.OperatingSystemSiteAssociationCreateInput{
				OperatingSystemID: id, SiteID: st.ID, Status: cdbm.OperatingSystemSiteAssociationStatusSynced, CreatedBy: ipu.ID,
			})
			require.NoError(t, err)
			backdateOssaCreated(ctx, t, dbSession, id, 2*cutil.DefaultInventoryReceiptInterval)
			return id
		}
		osA := mkOS("paged-os-a")
		osB := mkOS("paged-os-b")
		osC := mkOS("paged-os-c") // absent from the reported set: must be deleted, but only after the final page

		reportedProto := func(id uuid.UUID, name string) *corev1.OperatingSystem {
			return &corev1.OperatingSystem{
				Id:         &corev1.OperatingSystemId{Value: id.String()},
				Name:       name,
				Type:       corev1.OperatingSystemType_OS_TYPE_IPXE,
				Status:     corev1.TenantState_READY,
				IsActive:   true,
				IpxeScript: cutil.GetPtr("#!ipxe\n"),
				Updated:    time.Now().Format(time.RFC3339),
			}
		}

		// The full reported set (spans both pages) travels in every page's ItemIds.
		itemIDs := []string{osA.String(), osB.String()}

		// Page 1 of 2 reports only osA, but ItemIds carries the full set {osA, osB}.
		page1 := &corev1.OperatingSystemInventory{
			InventoryStatus:  corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			OperatingSystems: []*corev1.OperatingSystem{reportedProto(osA, "paged-os-a")},
			Timestamp:        timestamppb.Now(),
			InventoryPage:    &corev1.InventoryPage{CurrentPage: 1, TotalPages: 2, PageSize: 1, TotalItems: 2, ItemIds: itemIDs},
		}
		require.NoError(t, newManageOsImage().UpdateOperatingSystemsInDB(ctx, st.ID, page1))

		// After page 1, no deletion may have run: osC (absent from ItemIds) and osB
		// (absent from page 1's OperatingSystems) must both still exist.
		_, err := osDAO.GetByID(ctx, nil, osC, nil)
		require.NoError(t, err, "osC must not be deleted before the final page")
		_, err = osDAO.GetByID(ctx, nil, osB, nil)
		require.NoError(t, err, "osB must not be deleted by an earlier page that omits it from OperatingSystems")

		// Page 2 of 2 (final) reports osB; ItemIds still carries the full set {osA, osB}.
		page2 := &corev1.OperatingSystemInventory{
			InventoryStatus:  corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			OperatingSystems: []*corev1.OperatingSystem{reportedProto(osB, "paged-os-b")},
			Timestamp:        timestamppb.Now(),
			InventoryPage:    &corev1.InventoryPage{CurrentPage: 2, TotalPages: 2, PageSize: 1, TotalItems: 2, ItemIds: itemIDs},
		}
		require.NoError(t, newManageOsImage().UpdateOperatingSystemsInDB(ctx, st.ID, page2))

		// Final page: deletion runs against the full ItemIds set. osA and osB survive; osC is gone.
		_, err = osDAO.GetByID(ctx, nil, osA, nil)
		require.NoError(t, err, "osA reported in ItemIds must survive")
		_, err = osDAO.GetByID(ctx, nil, osB, nil)
		require.NoError(t, err, "osB reported in ItemIds must survive")
		_, err = osDAO.GetByID(ctx, nil, osC, nil)
		assert.ErrorIs(t, err, cdb.ErrDoesNotExist, "osC absent from the full reported set must be soft-deleted on the final page")
	})

	t.Run("creates tenant-owned Templated iPXE OS when reported with tenant_organization_id", func(t *testing.T) {
		ip := util.TestBuildInfrastructureProvider(t, dbSession, "provider-tenant-create", "provider-tenant-create-org", ipu)
		st := util.TestBuildSite(t, dbSession, ip, "site-tenant-create", cdbm.SiteStatusRegistered, nil, ipu)

		tnOrg := "tenant-create-org"
		tnu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{tnOrg}, []string{"FORGE_TENANT_ADMIN"})
		tn := util.TestBuildTenant(t, dbSession, "tenant-create", tnOrg, nil, tnu)

		tmpl, err := templateDAO.Create(ctx, nil, cdbm.IpxeTemplateCreateInput{
			ID: uuid.New(), Name: "tmpl-tenant-create", Template: "#!ipxe\n", Visibility: "Public",
		})
		require.NoError(t, err)
		_, err = itsaDAO.Create(ctx, nil, cdbm.IpxeTemplateSiteAssociationCreateInput{IpxeTemplateID: tmpl.ID, SiteID: st.ID})
		require.NoError(t, err)

		osID := uuid.New()
		inventory := &corev1.OperatingSystemInventory{
			InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			OperatingSystems: []*corev1.OperatingSystem{
				{
					Id:                   &corev1.OperatingSystemId{Value: osID.String()},
					Name:                 "reported-tenant-os",
					Type:                 corev1.OperatingSystemType_OS_TYPE_TEMPLATED_IPXE,
					Status:               corev1.TenantState_READY,
					IsActive:             true,
					IpxeTemplateId:       &corev1.IpxeTemplateId{Value: tmpl.ID.String()},
					TenantOrganizationId: cutil.GetPtr(tnOrg),
					Updated:              time.Now().Format(time.RFC3339),
				},
			},
			Timestamp: timestamppb.Now(),
		}

		require.NoError(t, newManageOsImage().UpdateOperatingSystemsInDB(ctx, st.ID, inventory))

		created, err := osDAO.GetByID(ctx, nil, osID, nil)
		require.NoError(t, err)
		require.NotNil(t, created)
		require.NotNil(t, created.TenantID, "an OS reported with a tenant_organization_id is tenant-owned")
		assert.Equal(t, tn.ID, *created.TenantID)
		assert.Equal(t, tnOrg, created.Org)
		assert.Nil(t, created.InfrastructureProviderID, "a tenant-owned OS is not provider-owned")
	})

	t.Run("clears provider ownership when a single-site OS becomes tenant-owned", func(t *testing.T) {
		ip := util.TestBuildInfrastructureProvider(t, dbSession, "provider-flip", "provider-flip-org", ipu)
		st := util.TestBuildSite(t, dbSession, ip, "site-flip", cdbm.SiteStatusRegistered, nil, ipu)

		tnOrg := "tenant-flip-org"
		tnu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{tnOrg}, []string{"FORGE_TENANT_ADMIN"})
		tn := util.TestBuildTenant(t, dbSession, "tenant-flip", tnOrg, nil, tnu)

		tmpl, err := templateDAO.Create(ctx, nil, cdbm.IpxeTemplateCreateInput{
			ID: uuid.New(), Name: "tmpl-flip", Template: "#!ipxe\n", Visibility: "Public",
		})
		require.NoError(t, err)
		_, err = itsaDAO.Create(ctx, nil, cdbm.IpxeTemplateSiteAssociationCreateInput{IpxeTemplateID: tmpl.ID, SiteID: st.ID})
		require.NoError(t, err)

		// Existing single-site OS is provider-owned (InfrastructureProviderID set,
		// TenantID nil).
		osID := uuid.New()
		_, err = osDAO.Create(ctx, nil, cdbm.OperatingSystemCreateInput{
			ID: osID, Name: "flip-os", Org: st.Org, InfrastructureProviderID: &ip.ID,
			OsType: cdbm.OperatingSystemTypeTemplatedIPXE, IpxeTemplateId: cutil.GetPtr(tmpl.ID.String()),
			Status: cdbm.OperatingSystemStatusReady, CreatedBy: ipu.ID,
		})
		require.NoError(t, err)
		_, err = ossaDAO.Create(ctx, nil, cdbm.OperatingSystemSiteAssociationCreateInput{
			OperatingSystemID: osID, SiteID: st.ID, Status: cdbm.OperatingSystemSiteAssociationStatusSynced, CreatedBy: ipu.ID,
		})
		require.NoError(t, err)

		// The Site now reports the OS with a tenant_organization_id: ownership flips
		// from provider-owned to tenant-owned.
		inventory := &corev1.OperatingSystemInventory{
			InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			OperatingSystems: []*corev1.OperatingSystem{
				{
					Id:                   &corev1.OperatingSystemId{Value: osID.String()},
					Name:                 "flip-os",
					Type:                 corev1.OperatingSystemType_OS_TYPE_TEMPLATED_IPXE,
					Status:               corev1.TenantState_READY,
					IsActive:             true,
					IpxeTemplateId:       &corev1.IpxeTemplateId{Value: tmpl.ID.String()},
					TenantOrganizationId: cutil.GetPtr(tnOrg),
					Updated:              time.Now().Add(time.Hour).Format(time.RFC3339),
				},
			},
			Timestamp: timestamppb.Now(),
		}
		require.NoError(t, newManageOsImage().UpdateOperatingSystemsInDB(ctx, st.ID, inventory))

		updated, err := osDAO.GetByID(ctx, nil, osID, nil)
		require.NoError(t, err)
		require.NotNil(t, updated.TenantID, "ownership must flip to tenant-owned")
		assert.Equal(t, tn.ID, *updated.TenantID)
		assert.Equal(t, tnOrg, updated.Org)
		assert.Nil(t, updated.InfrastructureProviderID, "the now-inactive provider ownership column must be cleared")
	})

	t.Run("does not import an OS reported with an unknown tenant_organization_id", func(t *testing.T) {
		ip := util.TestBuildInfrastructureProvider(t, dbSession, "provider-unknown-org", "provider-unknown-org-org", ipu)
		st := util.TestBuildSite(t, dbSession, ip, "site-unknown-org", cdbm.SiteStatusRegistered, nil, ipu)

		tmpl, err := templateDAO.Create(ctx, nil, cdbm.IpxeTemplateCreateInput{
			ID: uuid.New(), Name: "tmpl-unknown-org", Template: "#!ipxe\n", Visibility: "Public",
		})
		require.NoError(t, err)
		_, err = itsaDAO.Create(ctx, nil, cdbm.IpxeTemplateSiteAssociationCreateInput{IpxeTemplateID: tmpl.ID, SiteID: st.ID})
		require.NoError(t, err)

		osID := uuid.New()
		inventory := &corev1.OperatingSystemInventory{
			InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			OperatingSystems: []*corev1.OperatingSystem{
				{
					Id:                   &corev1.OperatingSystemId{Value: osID.String()},
					Name:                 "reported-unknown-org-os",
					Type:                 corev1.OperatingSystemType_OS_TYPE_TEMPLATED_IPXE,
					Status:               corev1.TenantState_READY,
					IsActive:             true,
					IpxeTemplateId:       &corev1.IpxeTemplateId{Value: tmpl.ID.String()},
					TenantOrganizationId: cutil.GetPtr("org-with-no-matching-tenant"),
					Updated:              time.Now().Format(time.RFC3339),
				},
			},
			Timestamp: timestamppb.Now(),
		}

		// The reconcile cycle must not fail wholesale on an unattributable OS.
		require.NoError(t, newManageOsImage().UpdateOperatingSystemsInDB(ctx, st.ID, inventory))

		// The OS is neither created nor associated with the Site: an OS whose
		// tenant_organization_id matches no REST Tenant cannot be attributed and is
		// skipped rather than stored orphaned (invisible to every caller).
		_, gerr := osDAO.GetByID(ctx, nil, osID, nil)
		require.ErrorIs(t, gerr, cdb.ErrDoesNotExist, "an OS with an unknown tenant_organization_id must not be imported")

		ossas, _, oerr := ossaDAO.GetAll(ctx, nil, cdbm.OperatingSystemSiteAssociationFilterInput{
			OperatingSystemIDs: []uuid.UUID{osID},
		}, paginator.PageInput{}, nil)
		require.NoError(t, oerr)
		assert.Empty(t, ossas, "no Site association is created for a skipped OS")
	})

	t.Run("does not overwrite a multi-site OS reported by a Site", func(t *testing.T) {
		ip := util.TestBuildInfrastructureProvider(t, dbSession, "provider-multi-update", "provider-multi-update-org", ipu)
		st1 := util.TestBuildSite(t, dbSession, ip, "site-multi-update-1", cdbm.SiteStatusRegistered, nil, ipu)
		st2 := util.TestBuildSite(t, dbSession, ip, "site-multi-update-2", cdbm.SiteStatusRegistered, nil, ipu)

		tmpl, err := templateDAO.Create(ctx, nil, cdbm.IpxeTemplateCreateInput{
			ID: uuid.New(), Name: "tmpl-multi-update", Template: "#!ipxe\n", Visibility: "Public",
		})
		require.NoError(t, err)
		_, err = itsaDAO.Create(ctx, nil, cdbm.IpxeTemplateSiteAssociationCreateInput{IpxeTemplateID: tmpl.ID, SiteID: st1.ID})
		require.NoError(t, err)

		osID := uuid.New()
		_, err = osDAO.Create(ctx, nil, cdbm.OperatingSystemCreateInput{
			ID: osID, Name: "rest-owned-multi-site-os", Org: st1.Org, InfrastructureProviderID: &ip.ID,
			OsType: cdbm.OperatingSystemTypeTemplatedIPXE, IpxeTemplateId: cutil.GetPtr(tmpl.ID.String()),
			Status: cdbm.OperatingSystemStatusReady, CreatedBy: ipu.ID,
		})
		require.NoError(t, err)
		// Two associations => carbide-rest is the source of truth for the definition.
		for _, s := range []*cdbm.Site{st1, st2} {
			_, err = ossaDAO.Create(ctx, nil, cdbm.OperatingSystemSiteAssociationCreateInput{
				OperatingSystemID: osID, SiteID: s.ID, Status: cdbm.OperatingSystemSiteAssociationStatusSynced, CreatedBy: ipu.ID,
			})
			require.NoError(t, err)
		}

		// st1 reports a newer definition (rename). Because the OS is associated with more
		// than one Site, REST owns the definition and the rename must be ignored.
		inventory := &corev1.OperatingSystemInventory{
			InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			OperatingSystems: []*corev1.OperatingSystem{
				{
					Id:             &corev1.OperatingSystemId{Value: osID.String()},
					Name:           "renamed-should-not-apply",
					Type:           corev1.OperatingSystemType_OS_TYPE_TEMPLATED_IPXE,
					Status:         corev1.TenantState_READY,
					IsActive:       true,
					IpxeTemplateId: &corev1.IpxeTemplateId{Value: tmpl.ID.String()},
					Updated:        time.Now().Add(time.Hour).Format(time.RFC3339),
				},
			},
			Timestamp: timestamppb.Now(),
		}
		require.NoError(t, newManageOsImage().UpdateOperatingSystemsInDB(ctx, st1.ID, inventory))

		unchanged, err := osDAO.GetByID(ctx, nil, osID, nil)
		require.NoError(t, err)
		assert.Equal(t, "rest-owned-multi-site-os", unchanged.Name, "multi-site OS definition is REST-owned and must not be overwritten by a Site")
	})

	t.Run("does not soft-delete a multi-site OS absent from Site inventory", func(t *testing.T) {
		ip := util.TestBuildInfrastructureProvider(t, dbSession, "provider-multi-del", "provider-multi-del-org", ipu)
		st1 := util.TestBuildSite(t, dbSession, ip, "site-multi-del-1", cdbm.SiteStatusRegistered, nil, ipu)
		st2 := util.TestBuildSite(t, dbSession, ip, "site-multi-del-2", cdbm.SiteStatusRegistered, nil, ipu)

		osID := uuid.New()
		_, err := osDAO.Create(ctx, nil, cdbm.OperatingSystemCreateInput{
			ID: osID, Name: "rest-owned-multi-site-del-os", Org: st1.Org, InfrastructureProviderID: &ip.ID,
			OsType: cdbm.OperatingSystemTypeIPXE, IpxeScript: cutil.GetPtr("#!ipxe\n"),
			Status: cdbm.OperatingSystemStatusReady, CreatedBy: ipu.ID,
		})
		require.NoError(t, err)
		for _, s := range []*cdbm.Site{st1, st2} {
			_, err = ossaDAO.Create(ctx, nil, cdbm.OperatingSystemSiteAssociationCreateInput{
				OperatingSystemID: osID, SiteID: s.ID, Status: cdbm.OperatingSystemSiteAssociationStatusSynced, CreatedBy: ipu.ID,
			})
			require.NoError(t, err)
		}

		// st1 reports an empty inventory. The OS is associated with more than one Site,
		// so REST owns it and it must not be soft-deleted by absence.
		inventory := &corev1.OperatingSystemInventory{
			InventoryStatus:  corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			OperatingSystems: []*corev1.OperatingSystem{},
			Timestamp:        timestamppb.Now(),
		}
		require.NoError(t, newManageOsImage().UpdateOperatingSystemsInDB(ctx, st1.ID, inventory))

		survivor, err := osDAO.GetByID(ctx, nil, osID, nil)
		require.NoError(t, err, "multi-site OS is REST-owned and must not be soft-deleted by absence")
		require.NotNil(t, survivor)
	})

	t.Run("returns error for nil inventory", func(t *testing.T) {
		ip := util.TestBuildInfrastructureProvider(t, dbSession, "provider-nil", "provider-nil-org", ipu)
		st := util.TestBuildSite(t, dbSession, ip, "site-nil", cdbm.SiteStatusRegistered, nil, ipu)

		err := newManageOsImage().UpdateOperatingSystemsInDB(ctx, st.ID, nil)
		assert.Error(t, err)
	})
}

func TestNewManageOsImage(t *testing.T) {
	type args struct {
		dbSession      *cdb.Session
		siteClientPool *sc.ClientPool
	}

	dbSession := &cdb.Session{}
	keyPath, certPath := config.SetupTestCerts(t)
	defer os.Remove(keyPath)
	defer os.Remove(certPath)

	cfg := config.NewConfig()
	cfg.SetTemporalCertPath(certPath)
	cfg.SetTemporalKeyPath(keyPath)
	cfg.SetTemporalCaPath(certPath)
	tcfg, err := cfg.GetTemporalConfig()
	assert.NoError(t, err)
	scp := sc.NewClientPool(tcfg)

	tests := []struct {
		name string
		args args
		want ManageOsImage
	}{
		{
			name: "test new ManageOsImage instantiation",
			args: args{
				dbSession:      dbSession,
				siteClientPool: scp,
			},
			want: ManageOsImage{
				dbSession:      dbSession,
				siteClientPool: scp,
			},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			if got := NewManageOsImage(tt.args.dbSession, tt.args.siteClientPool); !reflect.DeepEqual(got, tt.want) {
				t.Errorf("NewManageOsImage() = %v, want %v", got, tt.want)
			}
		})
	}
}
