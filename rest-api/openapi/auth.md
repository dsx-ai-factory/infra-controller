{/* <!-- rumdl-disable MD041 --> */}

This guide explains how to configure authentication and authorization for the NICo REST API.

### Overview

NICo REST API uses JWT bearer tokens for authentication. For every API request, the service validates the token signature and issuer, then uses configured claim mappings to determine the caller's organization and roles.

Authorization is role based. NICo supports two roles:

- `PROVIDER_ADMIN` can manage provider-owned resources and allocate capacity to tenants.
- `TENANT_ADMIN` can manage tenant-owned resources after the tenant is initialized or receives allocations.

The organization and role that NICo derives from the token determine which API flows are available to the caller. After authentication is configured, API users normally start by retrieving their current Service Account, Infrastructure Provider, or Tenant as described in the [Getting Started](/infra-controller/rest-api-reference/getting-started) section.

Configuring authentication is a Day 0 task. Once it is in place, the Day 1 operator workflow for creating tenants, linking them to an infrastructure provider, and allocating capacity is [Tenant Management](https://docs.nvidia.com/infra-controller/documentation/configuration-day-1/tenant-management).

The sequence diagram below illustrates the typical authentication and authorization flow when using issuer config.

```mermaid
sequenceDiagram
  participant User
  participant Issuer as Issuer Token Endpoint
  participant NICO as NICo REST API
  participant JWKS as Issuer JWKS Endpoint

  User->>Issuer: Request token
  Issuer-->>User: Return JWT
  User->>NICO: API request with Authorization: Bearer JWT
  NICO->>JWKS: Fetch signing keys
  JWKS-->>NICO: Return JWKS
  Note over NICO,JWKS: JWKS is fetched at most once every 10s
  NICO->>NICO: Validate token and map claims using auth config
  alt JWT and mapped claims are valid
    NICO-->>User: Accept request
  else JWT or mapped claims are invalid
    NICO-->>User: Reject request
  end
```

Additional auth configuration details are documented in [`rest-api/auth/README.md`](https://github.com/dsx-ai-factory/infra-controller/blob/main/rest-api/auth/README.md).

### Choose an Authentication Mode

NICo REST API supports two authentication configuration modes:

- Configure one or more external JWT issuers under `issuers`.
- Configure the built-in Keycloak integration under `keycloak`.

Use only one mode for a deployment. Helm values document `issuers` and `keycloak` as mutually exclusive. When Keycloak is disabled, at least one issuer should be configured.

### Where to Configure Authentication

Authentication is part of the REST API configuration.

For local or direct REST API configuration, update `issuers` or `keycloak` in [`rest-api/api/config.yaml`](https://github.com/dsx-ai-factory/infra-controller/blob/main/rest-api/api/config.yaml):

```yaml
issuers:
  - name: acme-corp-sso
    issuer: "https://auth.example.com"
    jwks: "https://auth.example.com/.well-known/jwks.json"
    audiences: ["nico-api"]
    claimMappings:
      - orgName: "acme-corp-provider"
        orgDisplayName: "ACME Corp Provider"
        roles: ["PROVIDER_ADMIN"]
      - orgName: "acme-corp-tenant"
        orgDisplayName: "ACME Corp Tenant"
        roles: ["TENANT_ADMIN"]
```

For Helm deployments, set the same values under `config` in [`helm/rest/nico-rest/charts/nico-rest-api/values.yaml`](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm/rest/nico-rest/charts/nico-rest-api/values.yaml):

```yaml
config:
  issuers:
    - name: acme-corp-sso
      issuer: "https://auth.example.com"
      jwks: "https://auth.example.com/.well-known/jwks.json"
      audiences: ["nico-api"]
      claimMappings:
        - orgName: "acme-corp-provider"
          orgDisplayName: "ACME Corp Provider"
          roles: ["PROVIDER_ADMIN"]
        - orgName: "acme-corp-tenant"
          orgDisplayName: "ACME Corp Tenant"
          roles: ["TENANT_ADMIN"]
```

For Kustomize deployments, set the same values in the REST API ConfigMap at [`rest-api/deploy/kustomize/base/api/configmap.yaml`](https://github.com/dsx-ai-factory/infra-controller/blob/main/rest-api/deploy/kustomize/base/api/configmap.yaml) under `data.config.yaml`:

```yaml
apiVersion: v1
kind: ConfigMap
metadata:
  name: nico-rest-api-config
data:
  config.yaml: |
    issuers:
      - name: acme-corp-sso
        issuer: "https://auth.example.com"
        jwks: "https://auth.example.com/.well-known/jwks.json"
        audiences: ["nico-api"]
        claimMappings:
          - orgName: "acme-corp-provider"
            orgDisplayName: "ACME Corp Provider"
            roles: ["PROVIDER_ADMIN"]
          - orgName: "acme-corp-tenant"
            orgDisplayName: "ACME Corp Tenant"
            roles: ["TENANT_ADMIN"]
```

After changing a Kubernetes ConfigMap or Helm value, restart or roll out the REST API pods so the service loads the updated configuration.

### Configure an External JWT Issuer

Use `issuers` when tokens are issued by an external identity provider. Each issuer entry tells NICo where to get signing keys, which issuer claim to trust, and how to map token claims to NICo organizations and roles.

```yaml
issuers:
  - name: "my-idp"
    issuer: "https://auth.example.com"
    jwks: "https://auth.example.com/.well-known/jwks.json"
    jwksTimeout: "5s"
    audiences: ["nico-api"]
    scopes: ["openid", "nico"]
    claimMappings:
      - orgName: "acme-corp-provider"
        orgDisplayName: "ACME Corp Provider"
        roles: ["PROVIDER_ADMIN"]
      - orgName: "acme-corp-tenant"
        orgDisplayName: "ACME Corp Tenant"
        roles: ["TENANT_ADMIN"]
```

Key fields:

- `name` is a unique name for this issuer configuration.
- `issuer` must exactly match the token `iss` claim.
- `jwks` is the identity provider's JWKS endpoint.
- `jwksTimeout` controls how long NICo waits when fetching signing keys. If omitted, the default is `5s`.
- `audiences` is optional. If set, the token `aud` claim must contain at least one configured audience.
- `scopes` is optional. If set, the token must contain all configured scopes. NICo checks the `scope`, `scopes`, and `scp` claims.
- `claimMappings` is required and controls the organization and roles assigned to authenticated users.
- A claim mapping may also set `audiences`. The token `aud` claim must contain at least one exact, case-sensitive match for the requested organization's mapping. If issuer and mapping audiences are both configured, both gates must pass.

#### Audience Matching Examples

Audience matching is an exact, case-sensitive overlap check. A configured list uses ANY-match semantics: the token needs at least one value from that list.

With one issuer-level audience:

```yaml
issuers:
  - name: "shared-issuer"
    issuer: "https://idp.example.com"
    jwks: "https://idp.example.com/.well-known/jwks.json"
    origin: "custom"
    audiences: ["api-audience"]
    claimMappings:
      - orgName: "tenant-org"
        orgDisplayName: "Tenant Organization"
        roles: ["TENANT_ADMIN"]
```

A token with `aud: ["api-audience", "tenant-client-a"]` passes because `api-audience` overlaps the configured issuer list.

With multiple issuer-level audiences:

```yaml
issuers:
  - name: "shared-issuer"
    issuer: "https://idp.example.com"
    jwks: "https://idp.example.com/.well-known/jwks.json"
    origin: "custom"
    audiences: ["api-audience", "admin-api-audience"]
    claimMappings:
      - orgName: "tenant-org"
        orgDisplayName: "Tenant Organization"
        roles: ["TENANT_ADMIN"]
```

The token needs either `api-audience` or `admin-api-audience`; it does not need both.

Mapping audiences can be used without issuer-level audiences:

```yaml
issuers:
  - name: "shared-issuer"
    issuer: "https://idp.example.com"
    jwks: "https://idp.example.com/.well-known/jwks.json"
    origin: "custom"
    claimMappings:
      - orgName: "automation-org"
        orgDisplayName: "Automation Organization"
        isServiceAccount: true
        audiences: ["automation-client-a"]
      - orgName: "tenant-org"
        orgDisplayName: "Tenant Organization"
        roles: ["TENANT_ADMIN"]
        audiences: ["tenant-client-a", "tenant-client-b"]
```

For `automation-org`, the token must contain `automation-client-a`. For `tenant-org`, either `tenant-client-a` or `tenant-client-b` is sufficient. In disconnected mode, this is the only service-account mapping allowed.

When issuer-level and mapping audiences are both configured, they are independent gates:

```yaml
issuers:
  - name: "shared-issuer"
    issuer: "https://idp.example.com"
    jwks: "https://idp.example.com/.well-known/jwks.json"
    origin: "custom"
    audiences: ["api-audience", "admin-api-audience"]
    claimMappings:
      - orgName: "automation-org"
        orgDisplayName: "Automation Organization"
        isServiceAccount: true
        audiences: ["automation-client-a", "automation-client-b"]
      - orgName: "tenant-org"
        orgDisplayName: "Tenant Organization"
        roles: ["TENANT_ADMIN"]
        audiences: ["tenant-client-a", "tenant-client-b"]
```

A token requesting `automation-org` needs:

- at least one of `api-audience` or `admin-api-audience`; and
- at least one of `automation-client-a` or `automation-client-b`.

A token requesting `tenant-org` needs:

- at least one of `api-audience` or `admin-api-audience`; and
- at least one of `tenant-client-a` or `tenant-client-b`.

For example, `aud: ["api-audience", "tenant-client-a"]` authorizes `tenant-org` but not `automation-org`.

NICo supports `RS256`, `RS384`, `RS512`, `PS256`, `PS384`, `PS512`, `ES256`, `ES384`, `ES512`, and `EdDSA` signed tokens.

### Claim Mapping Recipes

Claim mappings are the bridge between identity-provider claims and NICo authorization. Choose the mapping style that matches how your IdP represents users, organizations, and roles.

#### Service Account

Use this for machine-to-machine automation. A service account gets both provider and tenant admin roles for the configured organization, which is useful when building a SaaS on top of NICo with its own tenancy layer.

```yaml
claimMappings:
  - orgName: "automation"
    orgDisplayName: "Automation"
    isServiceAccount: true
```

When the REST API is configured in service account mode, API users should first call the [Retrieve Service Account endpoint](/infra-controller/rest-api-reference/api-reference/service-account/get-current-service-account). The service account organization can act as both provider and tenant for common bootstrap and automation workflows.

#### Static Organization and Static Roles

Use this for the simplest onboarding path: every token from the issuer maps to the same NICo organization and fixed roles.

```yaml
claimMappings:
  - orgName: "acme-corp"
    orgDisplayName: "ACME Corp"
    roles: ["TENANT_ADMIN"]
```

#### Static Organization and Dynamic Roles

Use this when every token belongs to the same organization, but the IdP controls each user's roles.

```yaml
claimMappings:
  - orgName: "acme-corp"
    orgDisplayName: "ACME Corp"
    rolesAttribute: "realm_access.roles"
```

The `rolesAttribute` value can use dot notation for nested claims. Roles may be provided as an array, such as `["TENANT_ADMIN"]`, or as a space-separated string, such as `"TENANT_ADMIN PROVIDER_ADMIN"`.

#### Dynamic Organization and Dynamic Roles

Use this for multi-tenant identity providers where organization and role information comes from token claims.

```yaml
claimMappings:
  - orgAttribute: "tenant_id"
    orgDisplayAttribute: "tenant_name"
    rolesAttribute: "nico_roles"
```

With this mapping, the decoded JWT payload should include matching claims:

```json
{
  "iss": "https://auth.example.com",
  "aud": "nico-api",
  "sub": "user-123",
  "tenant_id": "tenant-a",
  "tenant_name": "Tenant A",
  "nico_roles": ["TENANT_ADMIN"]
}
```

All three attributes support dot notation for nested claims. For example, if `orgAttribute` is `tenant.id`, `orgDisplayAttribute` is `tenant.displayName`, and `rolesAttribute` is `nico.roles`, the decoded JWT payload should look like this:

```json
{
  "iss": "https://auth.example.com",
  "aud": "nico-api",
  "sub": "user-123",
  "tenant": {
    "id": "tenant-a",
    "displayName": "Tenant A"
  },
  "nico": {
    "roles": ["TENANT_ADMIN"]
  }
}
```

Dynamic organizations cannot use an organization name already reserved by a static `orgName` mapping. A dynamic mapping may set `audiences`, but the same flat audience set gates every organization it resolves; audience values are not bound to resolved organization names.

### Common Configuration Examples

#### SaaS Service Account

Use this when building a SaaS on top of NICo with its own tenancy layer. NICo sees the SaaS backend as one automation identity with both provider and tenant privileges, while the SaaS application manages end-user tenants separately.

```yaml
issuers:
  - name: acme-corp-saas
    issuer: "https://auth.acme-corp.example.com"
    jwks: "https://auth.acme-corp.example.com/.well-known/jwks.json"
    audiences: ["nico-api"]
    claimMappings:
      - orgName: "acme-corp-saas"
        orgDisplayName: "ACME Corp SaaS"
        isServiceAccount: true
```

#### One Business with Provider and Tenant Teams

Use this when one team or group manages infrastructure and another team or group consumes it within the same business. Both teams authenticate through the same issuer, but NICo maps them to separate organizations and roles.

```yaml
issuers:
  - name: acme-corp-sso
    issuer: "https://login.acme-corp.example.com"
    jwks: "https://login.acme-corp.example.com/.well-known/jwks.json"
    audiences: ["nico-api"]
    claimMappings:
      - orgName: "acme-corp-infra"
        orgDisplayName: "ACME Corp Infrastructure Team"
        roles: ["PROVIDER_ADMIN"]
      - orgName: "acme-corp-platform"
        orgDisplayName: "ACME Corp Platform Team"
        roles: ["TENANT_ADMIN"]
```

#### Provider with Multiple Tenant IdPs

Use this when NICo has one provider organization and multiple tenant organizations that authenticate through different identity providers. The provider issuer maps only to `PROVIDER_ADMIN`; each tenant issuer maps only to its own `TENANT_ADMIN` organization.

```yaml
issuers:
  - name: acme-corp-provider
    issuer: "https://login.acme-corp.example.com"
    jwks: "https://login.acme-corp.example.com/.well-known/jwks.json"
    audiences: ["nico-api"]
    claimMappings:
      - orgName: "acme-corp-provider"
        orgDisplayName: "ACME Corp Provider"
        roles: ["PROVIDER_ADMIN"]
  - name: tenant-a
    issuer: "https://login.tenant-a.example.com"
    jwks: "https://login.tenant-a.example.com/.well-known/jwks.json"
    audiences: ["nico-api"]
    claimMappings:
      - orgName: "tenant-a"
        orgDisplayName: "Tenant A"
        roles: ["TENANT_ADMIN"]
  - name: tenant-b
    issuer: "https://login.tenant-b.example.com"
    jwks: "https://login.tenant-b.example.com/.well-known/jwks.json"
    audiences: ["nico-api"]
    claimMappings:
      - orgName: "tenant-b"
        orgDisplayName: "Tenant B"
        roles: ["TENANT_ADMIN"]
```

### Configure Keycloak

Use the `keycloak` section when deploying NICo with the built-in Keycloak integration.

```yaml
keycloak:
  enabled: true
  baseURL: http://keycloak.keycloak.svc.cluster.local:8082
  externalBaseURL: https://auth.nico.example.com
  realm: nico
  clientID: nico-cloud
  clientSecretPath: /var/secrets/keycloak/client-secret
  serviceAccount: true
  serviceAccountOrgs: [ncx]
```

Key fields:

- `enabled` turns on Keycloak integration.
- `baseURL` is the internal Keycloak base URL the REST API uses to fetch signing keys and exchange authorization codes for tokens.
- `externalBaseURL` is the Keycloak base URL used to construct the expected token issuer. Set it whenever Keycloak is enabled, including when browser login is not used, and omit the trailing `/`. The REST API expects `<externalBaseURL>/realms/<realm>` to exactly match the token's `iss` claim. In the example above, the issuer is `https://auth.nico.example.com/realms/nico`. An empty value or trailing `/` causes an issuer mismatch and token validation fails. Browser login also redirects users to `<externalBaseURL>/realms/<realm>/protocol/openid-connect/auth`, so their browsers must be able to reach this URL.
- `realm` is the Keycloak realm.
- `clientID` is the OAuth client ID.
- `clientSecretPath` is the file path where the client secret is mounted.
- `serviceAccount` enables service account features. When set to `true`, a `client_credentials` token that holds both `PROVIDER_ADMIN` and `TENANT_ADMIN` in an org listed in `serviceAccountOrgs` is accepted as a service account for that org. When set to `false`, no token is treated as a service account. Defaults to `false`.
- `serviceAccountOrgs` lists the only orgs whose clients can be service accounts, compared in lowercase. A client holding both roles in an org that isn't listed is not a service account. It is required when `serviceAccount` is `true`, otherwise the API fails to start. In disconnected mode it must list exactly one org, since a disconnected deployment has a single Site that only one org can claim.

Any client in the realm can use `client_credentials` tokens. Like a user token, each one needs a role in the requested org, and its roles decide what it can do. Only the service account described above is set up as its org's own Provider and Tenant.

Create the client secret in Kubernetes before enabling Keycloak:

```bash
kubectl create secret generic keycloak-client-secret \
  --namespace nico-rest \
  --from-literal=client-secret="${OAUTH_CLIENT_SECRET}" \
  --dry-run=client -o yaml | kubectl apply -f -
```

For Helm deployments, set `secrets.keycloakClientSecret` if the secret name differs from `keycloak-client-secret`. For Kustomize deployments, ensure the REST API Deployment mounts the secret at the path configured by `keycloak.clientSecretPath`.

#### Obtain a Keycloak Token for REST API Clients

The URL you use to call the REST API does not determine the token issuer. What matters is the issuer Keycloak puts in the token. For production Keycloak deployments, configure Keycloak to issue tokens with one canonical HTTPS issuer and set `externalBaseURL` to its base URL. Request tokens through a token endpoint approved for your deployment that issues tokens with that same `iss`.

For local evaluation, check the deployed `externalBaseURL` before choosing where to request a token. These examples assume the bundled development Keycloak has no configured `KC_HOSTNAME`, so it derives the issuer from the token request's scheme, host, and port:

- With the [Helm prerequisites defaults](/infra-controller/documentation/getting-started/quick-start-guide#acquire-a-keycloak-access-token), `externalBaseURL` is `http://keycloak.nico-rest:8082`. Use the Quick Start helper to obtain a service-account token inside the cluster, then forward the REST API to your workstation. A token requested from a `localhost` Keycloak port-forward has a different issuer. To sign in from your workstation instead, see [How a Human User Signs In](/infra-controller/documentation/configuration-day-1/tenant-management-with-keycloak#how-a-human-user-signs-in).
- With the Kustomize or `make kind-reset` defaults, `externalBaseURL` is `http://localhost:8082`; with the DevSpace or Tilt default, it is `http://localhost:18082`. Forward Keycloak to the configured local port and request the token using that exact `localhost` URL. A different port or `127.0.0.1` produces a different issuer. An in-cluster request to `keycloak.nico-rest:8082` does not match these defaults.

#### Browser Login Flow

The REST API runs the authorization code flow with PKCE on behalf of a backend-for-frontend (BFF). The BFF owns the browser session, the REST API does not keep any login state.

1. The BFF calls `POST /auth/login` with `email` and `redirectUri`. The response carries `authURL`, `state` and `codeVerifier`.
2. The BFF stores `state` and `codeVerifier` in the session of the browser that started the login, then redirects the browser to `authURL`. `codeVerifier` must stay on the server side and must never be placed in a URL or sent to the browser.
3. Keycloak redirects the browser back to `redirectUri` with `code` and `state`. The BFF compares that `state` with the one in the browser's session, and removes both stored values so they can't be used twice.
4. The BFF calls `POST /auth/callback` with `code`, `redirectUri`, `state` and `codeVerifier`.

The REST API signs `state` over `redirectUri` and the S256 challenge of `codeVerifier`, and it is valid for `15m`. The callback returns `400` when `state` was not issued by the REST API, has expired, was issued for a different `redirectUri`, or does not match `codeVerifier`, and it does so before the code is sent to Keycloak. A callback from a browser session that did not start the login has no matching `codeVerifier`, so a code and `state` from someone else's login are rejected. `401` means Keycloak refused the code.

Set the Keycloak client's `pkce.code.challenge.method` attribute to `S256` (Proof Key for Code Exchange Code Challenge Method in the admin console), so Keycloak also refuses an authorization request without a challenge. The realm imports in `helm-prereqs/keycloak/` and `rest-api/deploy/kustomize/base/keycloak/` set it. An existing realm is not re-imported, so set it on the client by hand. Every application that uses this client's authorization code flow must then send a challenge.

A BFF that generates its own `state`, or does not send `codeVerifier`, gets `400` on every callback. Deploy a BFF that follows the steps above together with this REST API version. Logins that are in flight during the upgrade fail and have to be started again.

If Keycloak is exposed through an ingress, only expose the public endpoints required for authentication and key discovery:

- `/realms/{realm}/protocol/openid-connect/certs`
- `/realms/{realm}/protocol/openid-connect/auth`
- `/realms/{realm}/broker/*/endpoint`

Block administrative and token-exchange paths, including `/admin/*` and `/realms/{realm}/protocol/openid-connect/token`, from external access unless your deployment explicitly requires them.

### Validation Rules

Use these rules when reviewing a configuration before rollout:

- Issuer names must be unique.
- The same issuer URL can only appear once.
- Static `orgName` values must be unique across all issuers.
- Static mappings require `orgDisplayName`.
- In disconnected mode, only one service account mapping is allowed across all issuers.
- Dynamic organization mappings are limited to one across all issuers.
- Dynamic organizations cannot claim statically configured organization names.
- Roles must be `TENANT_ADMIN`, `PROVIDER_ADMIN`, or both.

### Troubleshooting

If requests fail after authentication is enabled, check the token and REST API configuration together.

- `401 Unauthorized` with an audience error usually means the token `aud` claim does not match any configured `audiences`. Update the IdP client audience, update NICo `audiences`, or omit `audiences` if audience enforcement is not needed.
- `403 Forbidden` with an organization audience error means issuer validation passed, but token `aud` did not match the requested claim mapping's `audiences`.
- `403 Forbidden` with a scope error usually means the token is missing one or more configured `scopes`. NICo checks `scope`, `scopes`, and `scp`.
- Invalid token errors often come from an unreachable `jwks` URL, an unsupported signing key, or an `issuer` value that does not exactly match the token `iss` claim.
- Missing authorization usually means the selected `claimMappings` entry did not produce a valid organization and role set. Check `orgName`, `orgAttribute`, `roles`, and `rolesAttribute`.
- For Keycloak, compare the token's `iss` with `<externalBaseURL>/realms/<realm>`. If they differ, obtain a fresh token with the configured issuer. When Keycloak is enabled, ensure the client secret file is mounted at `clientSecretPath`; a missing path or file prevents the API from starting. A secret value that differs from the Keycloak client's secret breaks browser login, because `/auth/login` with `email` and `/auth/callback` both authenticate to Keycloak with it. It also causes `/auth/refresh` to fail and prevents `/auth/logout` from revoking the refresh token. Logout logs the Keycloak error but still returns success so the client can clear its local tokens.

After updating configuration, restart the REST API and inspect pod logs for configuration or token validation errors.
