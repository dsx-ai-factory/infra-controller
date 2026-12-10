# nico-bmc-proxy Helm Chart

This chart deploys `nico-bmc-proxy` and renders its main TOML config into the
`nico-bmc-proxy-config-files` ConfigMap.

## Redirect Handling

`bmcProxy.redirectMode` controls how the proxy handles BMC redirects:

- `follow_same_origin` is the default. Reqwest follows at most five redirects when every target
  keeps the original scheme, host, and effective port. A `307` or `308` that would require replaying
  a streamed request body is returned instead. When chaining, a redirect to the BMC's direct HTTPS
  address on port 443 is also returned instead of followed.
- `return_to_client` is experimental. The proxy returns safe redirects without following them;
  unsafe targets return `502`.

Automatically followed redirects do not re-run ACL authorization. Same-origin checks protect
credential scope; they do not establish that the redirected path is allowed for the principal.

For safe redirects returned to the client, the proxy removes the scheme and authority from
`Location`, preserving the path, query, and fragment. The client must send the same `Forwarded`
target on its follow-up request.

In either mode, a cross-origin target other than the recognized direct address of the same BMC, a
non-HTTP(S) target, or a malformed, credential-bearing, or otherwise unsafe target returns `502`
without exposing its `Location` - never followed or returned to clients.

Both modes rewrite a safe same-BMC `Location` on non-redirect responses, such as a Redfish session
creation `201`, to a relative reference. An unsafe `Location` on a non-redirect response is omitted
without changing the response status.

The chart renders this value as `NICO_BMC_PROXY__REDIRECTS__MODE`. Environment configuration has
higher precedence than TOML, so `bmcProxy.redirectMode` also overrides a `[redirects].mode` value in
`configFiles.nicoBmcProxyConfig`. Changing the Helm value changes the Deployment pod template and
rolls out the selected mode without rebuilding the image.

`carbide_bmc_proxy_redirects_total` counts observed redirect responses by mode, status, bounded
target classification, and disposition. It intentionally excludes BMC addresses and `Location`
contents.

## NICo API Endpoint

The proxy resolves targets and fetches their BMC and NVOS credentials from nico-api. The default
config dials `https://<apiServiceName>.<release-namespace>.svc.cluster.local:1079`, where
`apiServiceName` defaults to `nico-api` and an empty value also means `nico-api`. Sites that keep
the pre-2.0.0 Service name set `apiServiceName: carbide-api`, as
[`examples/carbide-legacy.yaml`](../../examples/carbide-legacy.yaml) does.

`configFiles.nicoBmcProxyConfig` replaces the default config, so `apiServiceName` does not apply
to it. Set the `[carbide_api]` table there instead, with all four keys as in the example under
[Configuring ACLs](#configuring-acls). Without that table, the proxy dials its built-in default,
`https://nico-api.nico-system.svc.cluster.local:1079`.

## Switch Client TLS

When switches' NVUE REST API requires a client certificate (NVUE mTLS), `switchTls` gives the
proxy its own. It is disabled by default. Enabled, the chart:

- creates a cert-manager `Certificate` named `switchTls.name` from `switchTls.issuerRef`, with the
  `digital signature` and `client auth` usages and the URI SANs in `switchTls.uris`, which must
  list at least one;
- mounts its Secret, `switchTls.secretName`, read-only at `switchTls.mountPath`; and
- sets all four keys of the proxy's [`tls.switch`](../../../crates/bmc-proxy/README.md#tlsswitch)
  through `NICO_BMC_PROXY__TLS__SWITCH__*` environment variables: the CA bundle from
  `switchTls.caCertPath`, the client certificate and key from `tls.crt` and `tls.key` under
  `switchTls.mountPath`, and `tls_server_name` from `switchTls.tlsServerName`, which, empty,
  unsets the name.

```yaml
switchTls:
  enabled: true
  uris:
    - spiffe://<trust-domain>/<nico-namespace>/sa/nico-bmc-proxy-switch
  tlsServerName: switches.example.internal
```

The issuer must be the site's switch issuer, whose CA the switches trust for client certificates,
and the switches' client policy must allow the URI identity. The issuer and any cert-manager
approver policy must allow the identity, duration, key profile, and usages.

`switchTls.caCertPath` defaults to `/var/run/secrets/nico-roots/ca.crt`, the site root the chart
mounts from `Secret/nico-roots`. It must validate the switches' server certificates. The chart
adds no other CA volume; if the switches use another CA, provide that mount through the
surrounding deployment mechanism. Leave `switchTls.tlsServerName` empty when every switch's
certificate carries its IP.

The environment variables take precedence over the TOML, so with `switchTls` enabled they also
override any `[tls.switch]` keys in a `configFiles.nicoBmcProxyConfig` override. With `switchTls`
disabled, the chart sets none of them, and a `[tls.switch]` table in that override still applies,
with files the deployment must provide. cert-manager renewals reach the mounted files, and the
proxy checks them on the first request to a switch at least five minutes after its last check, in
the background, reloading them when they changed, so a renewal needs no restart.

## Additional Client Authorization

The default configuration allows NICo API and DPS. To authorize another service without
replacing that configuration, add its principal, trusted SPIFFE service path, and ACL rules:

```yaml
bmcProxy:
  allowedPrincipals:
    - spiffe-service-id/inventory-reader
auth:
  additionalServiceBasePaths:
    - /inventory/sa/
  additionalAcls:
    spiffe-service-id/inventory-reader:
      - GET /redfish/v1/**
```

The client certificate must chain to the proxy's trusted CA and identify this service under
its configured SPIFFE trust domain, for example
`spiffe://nico.local/inventory/sa/inventory-reader`.

These lists default to empty. Principals and service paths extend the built-in lists, with
duplicates removed. ACL rules are strings; rules for an existing API or DPS principal append
after its built-in rules. Rule order is preserved and the first match wins, so appended rules
cannot restrict access already granted by an earlier rule. An ACL entry does not add its
principal to the allowlist automatically.

These settings apply only to the generated default TOML. A nonempty
`configFiles.nicoBmcProxyConfig` replaces it completely, including these additions. Use that
setting when replacing or restricting the built-in policy.

## Configuring ACLs

The proxy authorizes requests with the `[auth.acls]` section in `nico-bmc-proxy.toml`.
That section maps a caller principal such as `spiffe-service-id/nv-dps` to an ordered list
of ACL entries.

By default the chart ships a baseline config at
[`files/carbide-bmc-proxy.toml`](files/carbide-bmc-proxy.toml). To replace it from Helm values,
set `configFiles.nicoBmcProxyConfig` to the full TOML contents:

```yaml
configFiles:
  nicoBmcProxyConfig: |
    listen = "[::]:1079"
    metrics_endpoint = "[::]:1080"
    database_url = "postgres://replaced-by-env-var"
    allowed_principals = ["spiffe-service-id/nico-api", "spiffe-service-id/nv-dps"]

    [redirects]
    mode = "follow_same_origin"

    [tls]
    identity_pemfile_path = "/var/run/secrets/spiffe.io/tls.crt"
    identity_keyfile_path = "/var/run/secrets/spiffe.io/tls.key"
    root_cafile_path = "/var/run/secrets/spiffe.io/ca.crt"
    admin_root_cafile_path = "/etc/nico/nico-bmc-proxy/site/admin_root_cert_pem"

    [carbide_api]
    api_url = "https://nico-api.nico-system.svc.cluster.local:1079"
    root_ca = "/var/run/secrets/spiffe.io/ca.crt"
    client_cert = "/var/run/secrets/spiffe.io/tls.crt"
    client_key = "/var/run/secrets/spiffe.io/tls.key"

    [auth.trust]
    spiffe_trust_domain = "nico.local"
    spiffe_service_base_paths = ["/nico-system/sa/", "/default/sa/"]
    spiffe_machine_base_path = "/nico-system/machine/"
    additional_issuer_cns = []

    [auth.acls]
    "spiffe-service-id/nico-api" = [
      "GET /redfish/v1/Registries/%23*",
      "/**",
    ]
    "spiffe-service-id/nv-dps" = [
      "GET /redfish/v1",
      "GET,POST /redfish/v1/Managers/BMC/NodeManager/Domains",
      "GET,PATCH,DELETE /redfish/v1/Managers/BMC/NodeManager/Domains/*",
    ]
```

## ACL Entry Format

Each ACL entry is a string:

```text
[!]VERB[,VERB...] /path/pattern
```

Examples:

- `"/**"`
- `"GET /redfish/v1/**"`
- `"GET,POST /redfish/v1/Managers/BMC/NodeManager/Domains"`
- `"!POST,PATCH /redfish/v1/Systems/*/SecureBoot/**"`

Semantics:

- The leading `!` makes the rule a deny rule.
- If the verb list is omitted, the rule matches any method.
- Rules are evaluated in order and the first match wins.
- If no rule matches, access is denied.

Path wildcards:

- `*` matches exactly one path component.
- `prefix*` matches one path component with the given prefix.
- `*suffix` matches one path component with the given suffix.
- `**` matches zero or more path components.
- A single `*` may be the whole component, or appear at the beginning or end.
- `foo*bar` is not valid.
- Only one `**` is allowed per path pattern.

By default, allow wildcards do not consume percent escapes; each `%HH` must be written
explicitly, with case-insensitive hexadecimal digits. Structured allow entries can opt in
with `{ pattern = "/nvue_v1/**", allow_escapes = ["%2F", "%3A"] }`; omitted or empty
`allow_escapes` keeps the strict default. `["*"]` permits unrestricted wildcard escape
matching after path validation. This exception is scoped to the entry and accepts upstream
path-interpretation risks; existing shipped principals have no opt-in. Escapes stay encoded
during matching, so `%4A` and `%4a` match each other while literals remain distinct from `J`.
Deny wildcards remain broad.
Ambiguous request paths return `400` before ACL evaluation; other escaped paths need an explicit
allow or receive `403`. `allow_escapes` never overrides the pre-ACL path guard.
The chart's default API ACL includes `GET /redfish/v1/Registries/%23*` for escaped registry names.
Overrides in `configFiles.nicoBmcProxyConfig` must supply their own exceptions. See the
[complete path and ACL contract](../../../crates/bmc-proxy/README.md#authacls).

When converting Redfish-style documented endpoints to ACLs, replace templated path components
like `{id}` or `{session_id}` with `*`.

## Request Classes

The same TOML also takes `[[class]]` tables, which group requests by method,
path, and caller, and set how long the proxy waits on the BMC for each group
and how many of its requests it sends to a BMC at a time, and an `[admission]`
table, which limits the requests it sends to each BMC. Limits apply per
replica: with the chart's default `replicas: 2`, a BMC can receive up to twice
each limit. The baseline config declares neither, so every request gets the
default 60-second budget and is sent at once. See
[`crates/bmc-proxy/README.md` → `class`](../../../crates/bmc-proxy/README.md#class)
and [`admission`](../../../crates/bmc-proxy/README.md#admission) for the
format.
