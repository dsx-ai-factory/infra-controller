// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package migrations_test

import (
	_ "embed"
	"testing"

	"github.com/google/uuid"
	"github.com/stretchr/testify/require"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule/store/storetest"
)

//go:embed 20261213120000_remove_rack_group_domains.up.sql
var removeRackGroupDomainsUp string

func TestRemoveRackGroupDomainsMigration(t *testing.T) {
	ctx := t.Context()
	session := storetest.NewPostgresTestSession(t)
	derived, named := uuid.New(), uuid.New()
	_, err := session.DB.ExecContext(ctx,
		"INSERT INTO nvldomain (id, external_id) VALUES (?, 'group-01')", derived)
	require.NoError(t, err)
	_, err = session.DB.ExecContext(ctx, "INSERT INTO nvldomain (id, name) VALUES (?, 'manual')", named)
	require.NoError(t, err)
	for _, row := range []struct {
		name   string
		domain uuid.UUID
	}{{"derived-rack", derived}, {"named-rack", named}} {
		_, err = session.DB.ExecContext(ctx,
			"INSERT INTO rack (name, manufacturer, serial_number, nvldomain_id) VALUES (?, 'm', ?, ?)",
			row.name, row.name, row.domain)
		require.NoError(t, err)
	}

	_, err = session.DB.ExecContext(ctx, removeRackGroupDomainsUp)
	require.NoError(t, err)

	var domains []uuid.UUID
	require.NoError(t, session.DB.NewRaw("SELECT id FROM nvldomain").Scan(ctx, &domains))
	require.Equal(t, []uuid.UUID{named}, domains, "only rack-group Domains are removed")
	var racks []struct {
		Name        string
		NVLDomainID *uuid.UUID `bun:"nvldomain_id"`
	}
	require.NoError(t, session.DB.NewRaw("SELECT name, nvldomain_id FROM rack ORDER BY name").Scan(ctx, &racks))
	require.Len(t, racks, 2)
	require.Nil(t, racks[0].NVLDomainID, "a rack in a rack-group Domain is unassigned")
	require.Equal(t, &named, racks[1].NVLDomainID, "a rack in another Domain keeps it")
}
