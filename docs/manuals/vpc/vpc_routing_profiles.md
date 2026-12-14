# VPC Routing Profiles

This page describes how to create VPCs based on the routing profile configuration of the site. Routing profile configuration is part of the required baseline server configuration for successful VPC creation.

This page is intended for engineers who are responsible for configuring or operating a production API server.

To change the profile of an existing VPC, follow [Changing a VPC Routing Profile](changing_vpc_routing_profiles.md). That procedure covers VNI allocation, conditional reversal, and verification before releasing the previous VNI. Changing a VPC's profile does not change its tenant's profile.

## Core Concepts

### VPC

A VPC is the logical network container used for tenant workloads. It defines the tenant boundary for networking behavior and provides the parent context for related resources such as prefixes and segments.

### Network Virtualization Type

A VPC has a `network_virtualization_type` that determines how the platform implements networking for that VPC. There are two supported values:

- `FNN`: The production networking model
- `ETHERNET_VIRTUALIZER`: A legacy, deprecated, and not officially supported model. It may still appear in existing objects or older workflows, but it should not be treated as the target model for production planning.

> **Important**: The default applied when no virtualization type is supplied at VPC creation depends on the site and the interface used. On a site with native networking enabled — the default for all newly created sites — the REST API and `nicocli` default an unspecified type to `FNN`. On a site without native networking (a legacy site, or one explicitly downgraded), and when a VPC is created directly through the core gRPC API, the default remains `ETHERNET_VIRTUALIZER`. Regardless of the default, always specify the `FNN` option explicitly for VPCs on a production site so the intended model is never left to inference.

### Routing Profile Type

A VPC also has a `routing_profile_type`, which determines the routing policy class associated with that VPC.

Routing profile names are free-form strings, not a fixed enumeration. The names `EXTERNAL`, `INTERNAL`, `MAINTENANCE`, and `PRIVILEGED_INTERNAL` are conventional and commonly used, but they are not reserved or hardcoded by the API. Any name is accepted, provided it is defined as a key in `fnn.routing_profiles` in the API server configuration.

The API validates all supplied profile names against the configured profiles. Supplying an unknown name returns a `NOT_FOUND` error.

The stored `routing_profile_type` is returned on the `Vpc` resource in API responses. At creation, it reflects the explicitly selected or inherited profile. A successful VPC routing-profile change replaces that stored name.

> **REST API note**: REST translates the aliases `external`, `internal`, and `privileged-internal` to `EXTERNAL`, `INTERNAL`, and `PRIVILEGED_INTERNAL`. Other configured names pass through unchanged. VPC creation accepts names of 3 to 64 characters, starting with an ASCII letter and containing only ASCII letters, numbers, or dashes. The provider routing-profile update endpoint accepts names of 1 to 64 characters, as described in [Changing a VPC Routing Profile](changing_vpc_routing_profiles.md). Core validates the selected profile against the site's configuration and the tenant's permitted access tier.

### API Server Routing Profiles

The API server must define the available routing profiles under the `fnn.routing_profiles` section of the configuration file.

Each entry is keyed by the routing profile name and contains the site-specific routing behavior associated with that profile. This includes whether the profile is treated as internal or external, which route-policy settings apply, and the profile's `access_tier` value.

The `access_tier` field governs privilege enforcement between tenants and VPCs. Lower values represent broader (less-restricted) access; higher values represent narrower (more-restricted) access. A VPC cannot be created with a profile whose `access_tier` is lower than the tenant's profile `access_tier`. Every profile intended for production use must have an `access_tier` assigned.

The `default_tenant_routing_profile_type` field in the top-level server configuration controls which profile is assigned to new tenants when FNN is enabled and no profile is supplied at creation time. It defaults to `EXTERNAL` if not set:

```toml
default_tenant_routing_profile_type = "EXTERNAL"
```

## Relationship between network_virtualization_type and routing_profile_type

The `network_virtualization_type` and `routing_profile_type` settings are related, but they serve different purposes.

- The `network_virtualization_type` determines how the VPC is implemented (i.e. it selects the networking model).
- The `routing_profile_type` determines which routing policy the VPC uses.
- The API server `fnn.routing_profiles` configuration defines what each routing profile means at that site.

## How the API Selects a VPC Routing Profile

When a VPC is created, the API determines the routing profile as follows:

1. If the create request includes `routing_profile_type`, that value is used.
2. If the request does not include `routing_profile_type`, the API uses the tenant’s `routing_profile_type`.
3. The API then looks for a routing profile with the same name in `fnn.routing_profiles`.

The API also enforces access boundaries using the `access_tier` values defined in `fnn.routing_profiles`. A VPC cannot request a routing profile whose `access_tier` is lower than the tenant’s profile `access_tier`. Lower `access_tier` values represent broader access; higher values represent narrower access. For example, if `EXTERNAL` has `access_tier = 2` and `INTERNAL` has `access_tier = 1`, a tenant assigned `EXTERNAL` cannot create a VPC with profile `INTERNAL` because `1 < 2`. A tenant assigned `INTERNAL` can, however, create a VPC with profile `EXTERNAL`.

## Why Routing Profile Configuration Is Required in Production

Routing profile resolution is part of standard production-site VPC creation. The API uses the selected routing profile during VPC setup, including VNI allocation behavior. As a result, a production site must define the routing profiles that tenants and VPCs are expected to use.

Even if a site has legacy objects that use `ETHERNET_VIRTUALIZER`, production operations should still be planned around the `FNN` routing-profile model. The presence of the legacy virtualization type does not remove the need for correct FNN routing profile configuration.

## Required API Server Configuration

At a minimum, the API server should define every routing profile type that may be assigned to a tenant or used by a VPC.

A representative TOML example is shown below:

```toml
[fnn]

[fnn.routing_profiles.EXTERNAL]
internal = false
access_tier = 2
route_target_imports = []
route_targets_on_exports = []
leak_default_route_from_underlay = false
leak_tenant_host_routes_to_underlay = false

[fnn.routing_profiles.INTERNAL]
internal = true
access_tier = 1
route_target_imports = []
route_targets_on_exports = []
leak_default_route_from_underlay = false
leak_tenant_host_routes_to_underlay = false
```

If the site needs to support additional routing profile types, they should also be defined explicitly:

```toml
[fnn]

[fnn.routing_profiles.EXTERNAL]
internal = false
access_tier = 3
route_target_imports = []
route_targets_on_exports = []
leak_default_route_from_underlay = false
leak_tenant_host_routes_to_underlay = false

[fnn.routing_profiles.INTERNAL]
internal = true
access_tier = 2
route_target_imports = []
route_targets_on_exports = []
leak_default_route_from_underlay = false
leak_tenant_host_routes_to_underlay = false

[fnn.routing_profiles.MAINTENANCE]
internal = true
access_tier = 1
route_target_imports = []
route_targets_on_exports = []
leak_default_route_from_underlay = false
leak_tenant_host_routes_to_underlay = false

[fnn.routing_profiles.PRIVILEGED_INTERNAL]
internal = true
access_tier = 0
route_target_imports = []
route_targets_on_exports = []
leak_default_route_from_underlay = false
leak_tenant_host_routes_to_underlay = false
```

The exact route-target values, leak settings, and `access_tier` values are site-specific, but the profile names must exist and must match the API values exactly. The `access_tier` values must be assigned consistently across all profiles to reflect the intended access hierarchy.

## How Tenant Routing Profiles Affect VPC Creation

For a worked storage route-target policy and its return path, see
[Tenant Connectivity and Shared Services](tenant_connectivity.md#example-a-shared-storage-vrf).

Each tenant can have a `routing_profile_type`. In a production site, this serves as the default routing profile for VPCs created under that tenant. This has the following important consequences:

- If a VPC creation request does not specify `routing_profile_type`, the tenant's routing profile is used automatically.
- If the tenant is configured with a profile that is not present in `fnn.routing_profiles`, VPC creation will fail.
- An FNN VPC creation request must reference an existing tenant with a routing profile.

For this reason, tenant configuration and API server routing profile configuration must be managed together.

## Per-VPC Routing-Profile Overrides

The named profile supplies the baseline policy. `routingProfileOverrides` on a REST VPC create or update request replaces selected properties of that baseline for one VPC. Updating these overrides does not require editing site TOML or restarting the API server. Allow time for the DPU configuration to converge.

For REST updates, use `PATCH /v2/org/{org}/nico/vpc/{id}` in the owning tenant's organization. The caller needs the `TENANT_ADMIN` role suffix, access to the Site, and the `TargetedInstanceCreation` capability must be effective for the tenant at that Site. The VPC's virtualization type must support routing profiles, as FNN does. An unsupported type is rejected with HTTP `400`, and missing override privileges with HTTP `403`.

For example, this request body overrides the profile's imports with a control-plane service RT and a storage RT. The numbers are illustrative. Preserve every import required by the site's policy. Each RT is an object with `asn` and `vni` unsigned 32-bit integer fields. Set both explicitly to the values agreed with the network team. The `vni` member here is the RT's value, not a request to allocate or change the VPC's VNI.

```json
{
  "routingProfileOverrides": {
    "routeTargetImports": [
      { "asn": 64512, "vni": 50100 },
      { "asn": 64512, "vni": 50600 }
    ]
  }
}
```

The replacement semantics are significant:

- Omitting `routingProfileOverrides`, or sending it as `null`, preserves the VPC's existing override definition on update.
- Sending an object replaces the **whole existing override definition**. Include any existing overrides that must remain. Omitted properties inherit from the named profile, rather than from the previous override object.
- Within the object, an omitted or `null` property inherits its named-profile value. A present list replaces that profile list rather than appending to it. An empty list selects no entries from that profile property. Sending `{}` restores inheritance for all properties.
- `routeTargetsOnExports` follows the same rules for additional export tags. These lists do not remove the VPC's native RT, an optional site-wide common export RT, active peering imports, or site-wide additional imports that the DPU adds separately. See [Export Route-Targets](vpc_network_virtualization.md#export-route-targets-and-return-path-reachability).

Fetch the VPC before updating it. Afterward, callers with the required capability can inspect `effectiveRoutingProfile` once Site inventory has persisted the resolved policy reported by Core. The REST response omits the field until that value is available. It also omits the field for callers without the required capability. If Core reports no profile, Site inventory clears the cached value. Verify the DPU routes and application connectivity after the policy converges.

See the [REST schemas and operation descriptions](https://github.com/dsx-ai-factory/infra-controller/blob/main/rest-api/openapi/spec.yaml) for the complete override fields, and the [profile resolver](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/api-core/src/cfg/file.rs) for inheritance behavior.

## Tenant’s Default Routing Profile

When FNN is enabled, the API server assigns a default routing profile to each newly created tenant whose creation request does not supply one. This default is controlled by the `default_tenant_routing_profile_type` field in the API server configuration, and defaults to `EXTERNAL` if not set.

A tenant's routing profile can only be changed if *the tenant has no active FNN VPCs*. Otherwise, the API server rejects the update.

When FNN is enabled, `UpdateTenant` requests must include `routing_profile_type`. Clients updating only tenant metadata must preserve and resend the tenant's current profile.

This restriction exists because FNN VPC behavior depends on the tenant's permitted routing profile, and changing the tenant's profile while FNN VPCs already exist could invalidate assumptions made when those VPCs were created. Non-FNN VPCs do not consume tenant routing policy, so they do not block a profile change.

### Process for Changing a Tenant's Routing Profile

A Tenant's default routing profile can be changed via either the REST API (preferred route) or the [`nico-admin-cli`](#using-the-admin-cli). Follow this sequence for either method:

1. Confirm the tenant's current default routing profile.
2. Confirm that the destination routing profile is already defined in `fnn.routing_profiles` on the API server.
3. Verify that the tenant has no active FNN VPCs.
4. Update the tenant's `routing_profile_type`.
5. Verify that the tenant's default routing profile was successfully updated.

If the tenant has active FNN VPCs, those VPCs must be deleted before the tenant profile can be changed. Non-FNN VPCs can remain active.

### Using the REST API

The REST API changes a Tenant's default routing profile at one Site, which must be Registered with native networking enabled. If the Tenant has active FNN VPCs, or the Tenant changes concurrently, the request fails with HTTP 412; REST does not retry it.

A `PROVIDER_ADMIN` updates a Tenant by its REST Tenant ID. The Provider must own the Site, and the Tenant must have a Ready Tenant Account with that Provider. Replace the example host, organization, IDs, and bearer token with your deployment's values:

```http
PATCH /v2/org/example-provider/nico/tenant/12345678-1234-5678-90ab-cdef01234567/routing-profile HTTP/1.1
Host: api.example.com
Authorization: Bearer <access-token>
Content-Type: application/json

{
  "siteId": "497f6eca-6276-4993-bfeb-53cbbbba6f08",
  "defaultRoutingProfile": "internal"
}
```

A `TENANT_ADMIN` whose Tenant has effective TargetedInstanceCreation at the Site can change its own default by sending the same body to `PATCH /v2/org/{org}/nico/tenant/current/routing-profile`, or to the Tenant ID path with its own ID. The Tenant can select only a profile whose access tier is numerically greater than or equal to that of its current default; otherwise, the request fails with HTTP 403. An unset access tier counts as zero. After a Tenant moves to a numerically higher tier, which grants narrower access, it cannot select a broader profile again; only the Provider can restore one. When a user with both `TENANT_ADMIN` and `PROVIDER_ADMIN` updates the org's own Tenant by ID, the Provider rules apply if the Provider owns the Site and has a Ready account with that Tenant; otherwise, the Tenant rules apply.

REST translates `external`, `internal`, and `privileged-internal` to `EXTERNAL`, `INTERNAL`, and `PRIVILEGED_INTERNAL`; other configured names pass through unchanged. A Provider request for a profile that the Site does not define fails with HTTP 400. A Tenant request for such a profile fails with HTTP 403, because the profile is not among those the Tenant may select.

HTTP 200 returns the new `defaultRoutingProfile` and the `permittedRoutingProfiles` the Tenant may select when creating a VPC. The list contains only the default unless the Tenant has effective TargetedInstanceCreation at the Site. If the update commits but the permitted profiles cannot be retrieved afterward, the request fails with the retrieval error, and its message states that the default was updated. If a submitted update fails with HTTP 500, 503, or 504, it may have committed. Before submitting another request, retrieve the Tenant's profiles by sending `GET` to the same path with the `siteId` query parameter.

This is the recommended workflow for changing a Tenant's routing profile using the REST API. Replace the example host, organizations, IDs, and bearer token with your deployment's values.

1. Review the Tenant's current routing profiles at the Site.

   Request as a `PROVIDER_ADMIN` or `PROVIDER_VIEWER`:

   ```http
   GET /v2/org/example-provider/nico/tenant/12345678-1234-5678-90ab-cdef01234567/routing-profile?siteId=497f6eca-6276-4993-bfeb-53cbbbba6f08 HTTP/1.1
   Host: api.example.com
   Authorization: Bearer <access-token>
   ```

   Request as a `TENANT_ADMIN`:

   ```http
   GET /v2/org/example-tenant/nico/tenant/current/routing-profile?siteId=497f6eca-6276-4993-bfeb-53cbbbba6f08 HTTP/1.1
   Host: api.example.com
   Authorization: Bearer <access-token>
   ```

   In the response, `defaultRoutingProfile` is the Tenant's current default, and `permittedRoutingProfiles` lists the names of the profiles the Tenant may select at the Site. If the Tenant has effective TargetedInstanceCreation there, the list contains the default and every profile whose access tier is equal to or numerically higher than the default's; otherwise, it contains only the default. A Provider receives the same list, which describes the Tenant's choices rather than the profiles the Provider may assign. If the default is empty, a `PROVIDER_ADMIN` must set the initial profile through the Tenant ID endpoint before tenant self-service can be used.

2. Confirm that the desired routing profile is defined at the Site and that the caller may assign it:

   - A `PROVIDER_ADMIN` can assign any routing profile defined at the Site.
   - A `TENANT_ADMIN` can change its own default only if its Tenant has effective TargetedInstanceCreation at the Site, and the desired profile must appear in the `permittedRoutingProfiles` returned in step 1. Otherwise, the update fails with HTTP 403.

   To see full profile definitions rather than only their names, send the following request in the caller's own org. A `PROVIDER_ADMIN` or `PROVIDER_VIEWER` whose Provider owns the Site receives every profile. A `TENANT_ADMIN` whose Tenant has effective TargetedInstanceCreation at the Site sends the request to the Tenant's org, such as `example-tenant`, and receives only profiles whose access tier is equal to or numerically higher than that of its default:

   ```http
   GET /v2/org/example-provider/nico/site/routing-profile?siteId=497f6eca-6276-4993-bfeb-53cbbbba6f08 HTTP/1.1
   Host: api.example.com
   Authorization: Bearer <access-token>
   ```

   By default this request will return only 20 results at a time. Users can append the query parameters `pageSize=<value>` and `pageNumber=<value>` to the URL to control how many results are returned and which page of results they see. Ex: `GET /v2/org/example-provider/nico/site/routing-profile?siteId=497f6eca-6276-4993-bfeb-53cbbbba6f08&pageSize=50&pageNumber=2`.

   Users may add the optional `internal` and `minimumAccessTier` query parameters to filter the list. Both Providers and privileged `TENANT_ADMIN` users can retrieve a single routing profile definition by name by making a call to `GET /v2/org/{org}/nico/site/routing-profile/{profileName}?siteId=<site-id>`. For Tenant users, retrieving a profile whose access tier is below the Tenant's default (treating a profile with an unset tier as zero) or setting `minimumAccessTier` below that default fails with HTTP 403.

3. Confirm that the Tenant has no active FNN VPCs.

4. Apply the update.

   Request as a `PROVIDER_ADMIN`:

   ```http
   PATCH /v2/org/example-provider/nico/tenant/12345678-1234-5678-90ab-cdef01234567/routing-profile HTTP/1.1
   Host: api.example.com
   Authorization: Bearer <access-token>
   Content-Type: application/json

   {
     "siteId": "497f6eca-6276-4993-bfeb-53cbbbba6f08",
     "defaultRoutingProfile": "MAINTENANCE"
   }
   ```

   Request as a `TENANT_ADMIN`, assuming the Tenant's current default is `INTERNAL`, so that `external`, whose access tier is numerically higher, is among its permitted profiles:

   ```http
   PATCH /v2/org/example-tenant/nico/tenant/current/routing-profile HTTP/1.1
   Host: api.example.com
   Authorization: Bearer <access-token>
   Content-Type: application/json

   {
     "siteId": "497f6eca-6276-4993-bfeb-53cbbbba6f08",
     "defaultRoutingProfile": "external"
   }
   ```

5. Verify the update by repeating step 1.

### Using the admin-cli

The gRPC admin-cli supports tenant profile updates through the `tenant update` command.

The tenant organization ID is required as a positional argument:

```bash
nico-admin-cli tenant update <tenant-org> -p <profile>
```

**Examples**

```bash
nico-admin-cli tenant update example-org -p EXTERNAL
nico-admin-cli tenant update example-org -p INTERNAL
nico-admin-cli tenant update example-org -p PRIVILEGED_INTERNAL
nico-admin-cli tenant update example-org -p MAINTENANCE
```

The `-p` flag accepts any string. The supplied value must exactly match a key defined in `fnn.routing_profiles` in the API server configuration. The API validates the name and returns `NOT_FOUND` if the profile does not exist in the configuration.

As an alternative to checking the site configuration file, use the gRPC admin-cli to view the configured routing profiles and their names:

```bash
nico-admin-cli routing-profile show
```

Use one of the returned names as the `-p` value.

This is the recommended workflow for changing a tenant's routing profile using the admin-cli:

1. Review the current tenant record:

   `nico-admin-cli tenant show <tenant-org>`

2. Confirm the existence of the desired new routing profile within the list of configured profiles:

   `nico-admin-cli routing-profile show`

3. Confirm that the tenant has no active FNN VPCs.

4. Apply the update:

   ```bash
   nico-admin-cli tenant update <tenant-org> -p INTERNAL
   ```

5. Verify the update by repeating step 1.

The CLI also supports an optional version-match flag:

```bash
nico-admin-cli tenant update <tenant-org> -p INTERNAL -v <current-version>
```

This flag is optional. It is not a verbosity setting, but is used for optimistic concurrency checking and causes the update to be rejected if the tenant record has changed since it was last reviewed.

If the tenant still has active FNN VPCs, the command will fail. In this case, the existing FNN VPCs must be removed before the tenant routing profile can be changed.

### Operational implication

This means the tenant routing profile should be treated as a planning decision rather than a casual runtime toggle. It is possible to change while non-FNN VPCs remain active, but only when the tenant has no active FNN VPCs.

## Troubleshooting Example: External Routing Profile Not Found

Consider the following example error returned during VPC creation:

```text
RoutingProfile not found: EXTERNAL
```

This error should be interpreted as a routing profile lookup failure during VPC creation.

### What This Means

The API determined that the effective routing profile type of the VPC was `EXTERNAL`. It then attempted to look up a routing profile named `EXTERNAL` in the `fnn.routing_profiles` configuration for the API server. That lookup failed because no matching entry was defined.

### Why This Happens

This commonly occurs in the following situations:

- The tenant's routing profile type is `EXTERNAL`, and the VPC request did not override it.
- The VPC request explicitly requested `EXTERNAL`.
- The API server configuration does not contain `[fnn.routing_profiles.EXTERNAL]`.
- The configuration contains a similar profile, but the key name does not exactly match `EXTERNAL`.

### How to Resolve This Issue

The appropriate resolution is to add the missing routing profile definition to the API server configuration and ensure that the tenant and VPC are using a profile that is intentionally supported by the site.

A minimal TOML example is shown below:

```toml
[fnn]

[fnn.routing_profiles.EXTERNAL]
internal = false
access_tier = 2
route_target_imports = []
route_targets_on_exports = []
leak_default_route_from_underlay = false
leak_tenant_host_routes_to_underlay = false
```

After adding the profile, also verify the following:

1. The tenant exists.
2. The tenant's `routing_profile_type` is the one you intend to use.
3. The VPC request is either inheriting the correct tenant profile or explicitly requesting the correct profile.
4. The profile name in the configuration exactly matches the API value.

### Broader Lessons

This example illustrates an important operational rule: In a production site, all routing profile types that may be assigned to tenants or requested by VPCs must already be defined in the API server configuration.

### Additional Troubleshooting Checklist

When investigating VPC creation failures related to routing profiles, the following checks are recommended:

1. Confirm that `FNN` is enabled on the site.
2. Confirm that the required routing profile exists under `fnn.routing_profiles`.
3. Confirm that the profile name is spelled exactly as expected.
4. Check the tenant’s `routing_profile_type`.
5. Check whether the VPC request explicitly supplied the `routing_profile_type`.
6. Confirm that the requested or inherited routing profile is permitted for that tenant.
7. Confirm that the routing profile definitions needed by the site are present before creating or updating tenants and VPCs.

## Troubleshooting Example: No Internet Access in a VPC

A tenant reports that instances in their VPC have no external connectivity.

### What This Means

Instances reach destinations outside the overlay by following a default route present in the VPC’s overlay routing table. If no default route exists in the overlay, outbound traffic to external destinations is dropped.

### Why This Happens

There are several common causes, and distinguishing between them requires comparing the routing profile against the expected network deployment:

- **The routing profile does not import the correct route-target.**

  The VPC’s routing profile may not include a `route_target_imports` entry that causes a default route to be imported into the overlay. Without such an import, the VPC has no default route regardless of what the network advertises.

- **The routing profile is correct, but the network injection is not occurring.**

  Some deployment models intentionally omit a default-route route-target import from the profile and instead rely on the network to inject a default route by advertising a route that matches the VPC’s native route-target (`<ASN>:<VNI_OF_VPC>`). In this case the profile is configured as intended, but the expected network-side advertisement is absent or misconfigured.

- **The network device VRF is not importing the VPC’s route-targets.**

  Even when the VPC has a default route and can forward traffic outbound, the network device’s VRF may not be configured to import the route-targets present on VPC routes. If the VRF does not import those route-targets, the network has no visibility into VPC prefixes and cannot return traffic to instances. This produces the same symptom—no external connectivity—despite the overlay routing table appearing correct from the VPC side.

### How to Resolve This Issue

Contact the team that manages the network infrastructure. Provide the VPC's effective `route_target_imports` and `route_targets_on_exports`, including per-VPC overrides, its native RT, and `fnn.common_internal_route_target` when configured. See the [full export policy](vpc_network_virtualization.md#export-route-targets-and-return-path-reachability). Compare these values against the expected network deployment:

- Is this profile expected to import a specific route-target that carries a default route? If so, is that entry present and correct?
- Is this deployment relying on network injection via the VPC's native route-target? If so, is the network advertising the expected route?
- Is the network device VRF configured to import the route-targets present on routes exported by this VPC?

The resolution depends on the outcome of that comparison and lies with the network team, not with the API server routing profile configuration alone.
