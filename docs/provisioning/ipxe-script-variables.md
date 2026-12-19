# iPXE Script Variables

When a machine network-boots, NICo's PXE service serves it an iPXE script. That script sets a small
number of variables before running the boot instructions, so anything those instructions reference—
including a custom `ipxeScript` supplied through the REST API or an operating-system definition—can
use them instead of hard-coding a site's URLs.

The variables are set by the PXE service, so they always carry the URLs that particular machine can
reach. A machine on a segment that reaches NICo under a different name gets that name substituted
automatically; a script that hard-codes a hostname instead does not.

## Available Variables

| Variable | Value | Use It For |
|---|---|---|
| `${nico-service-url}` | The selected PXE service base URL | Service requests, cloud-init, and the bootstrap CA |
| `${base-url}` | The boot-artifact tree, `…/public/blobs/` | Chaining to a kernel, initrd, or EFI image NICo serves |
| `${tenant-cloudinit-url}` | The NoCloud datasource for an assigned instance | `ds=nocloud-net;s=${tenant-cloudinit-url}` in an OS install script |
| `${dpu-cloudinit-url}` | The BlueField kickstart endpoint | Internal—DPU provisioning only |
| `${scout-cloudinit-url}` | The discovery OS's NoCloud datasource | Internal—set on the Scout kernel command line only |
| `${nico-discovered-pxe-url}` | The PXE URL read from DHCPv4 option 43, suboption 72 | Internal—used by the embedded bootstrap |
| `${cloudinit-url}` | Alias of `${tenant-cloudinit-url}` | **Deprecated**—refer to [Deprecations](#deprecations). |

`${dpu-cloudinit-url}` and `${scout-cloudinit-url}` are listed for completeness. They serve NICo's own
provisioning flows, and referencing them from a tenant script will not do anything useful.

## Configure the PXE Service URL

To use your own HTTP PXE endpoint instead of `carbide-pxe.forge` or numeric server IPs, configure
the same URL in both `nico-api` and `nico-dhcp` Helm values (for example `http://boot.example.com`,
adding a port such as `:8080` only if the service listens on a non-standard port, with no trailing
slash). Stock DPU agents still require `carbide-pxe.forge` to remain resolvable at startup (refer to
[DNS Service Endpoints](../configuration/dns-service-endpoints.md)).

```yaml
nico-api:
  nicoPxeServiceUrl: "http://boot.example.com"
nico-dhcp:
  config:
    kea:
      hookParameters:
        nicoPxeServiceUrl: "http://boot.example.com"
```

Both default to `""` (omitted from generated config; whitespace-only values are passed unchanged).
For direct configuration, set top-level `nico_pxe_service_url` in `nico-api` TOML and
`"nico-pxe-service-url"` in `nico-dhcp`'s `hooks-libraries` `parameters` (note that
`configFiles.nicoApiConfig`, `siteConfig.nicoApiSiteConfig`, `CARBIDE_API_` env vars, and
`config.keaConfigJsonRaw` can override generated Helm config).

| Consumer | URL Precedence |
|---|---|
| Firmware (`ipxe.efi`, DHCPv4 option 67) | Per-machine `booturl` → PXE service URL → `http://<provisioning-IPv4>:8080`. Numeric `next-server` always stays the provisioning IPv4 address; iPXE falls back to `http://${next-server}` when suboption 72 is absent. |
| Service & cloud-init (`${nico-service-url}`, DPU CA/APT, Scout includes) | DHCPv4 suboption 72 (in iPXE scripts) → `external_pxe_url` (static-assignments segment, even if `""`) → `nico_pxe_service_url` → `CARBIDE_PXE_URL` (`http://carbide-pxe.forge`). API URLs stay independent. |
| Boot artifacts (`${base-url}`) | Per-host `static_pxe_url_override` → explicit nonempty `CARBIDE_STATIC_PXE_URL` (unset it rather than `""` to avoid relative URLs when no URL is advertised) → DHCP-advertised URL → `CARBIDE_PXE_URL` (`http://carbide-pxe.forge`). |
| Scout `newrootfs` | Explicit `newrootfs` (including `none`) → `${base-url}` only when DHCPv4 option 43 suboption 72 (`${nico-discovered-pxe-url}`) is present (a static override alone does not set it; otherwise Scout uses its built-in default). For Scout updates, serve valid `Last-Modified` metadata and either use a full image with [#9975](https://github.com/dsx-ai-factory/infra-controller/pull/9975) or keep the same image and `Last-Modified` value at both URLs (refer to [Scout Static Boot Asset Server](../configuration/dns-service-endpoints.md#nico-static-pxenico---static-boot-asset-server)). |
| Scout firmware downloads | `nico_pxe_service_url` → `pxe_public_base_url` (`http://carbide-pxe.forge:8080`). |

Operational notes:

- Keep the URL ≤ 209 bytes so option 43 fits on both `nico-dhcp` (245-byte hook limit) and DPU
  DHCP (255-byte limit with a 36-byte UUID; larger drops the reply) and option 67 stays in one
  fragment (`nico-dhcp` splits above 253 bytes; DPU falls back to provisioning IPv4 above 255 bytes).
- `nico-dhcp` also advertises the URL in DHCPv6 option 17 (enterprise 5703, suboption 72) when
  requested, though IPv6 client consumption, AAAA endpoints, and HTTPS fetches are not qualified and
  DPU DHCPv6 does not advertise it.

## Typical Use

The following example boots an OS installer with a cloud-init data source:

```text
#!ipxe
kernel ${base-url}/internal/x86_64/vmlinuz ip=dhcp autoinstall ds=nocloud-net;s=${tenant-cloudinit-url} initrd=initrd.magic
initrd ${base-url}/internal/x86_64/initrd
boot
```

The `${tenant-cloudinit-url}` data source serves the `user-data`, `meta-data`, `vendor-data`, and
`network-config` documents that the cloud-init NoCloud data source expects. `user-data` contains the
`userData` value from the machine's operating system. If no value is set, NICo serves an empty
document, and the boot continues.

## Deprecations

### ${cloudinit-url} Variable

**Deprecated in favor of `${tenant-cloudinit-url}`. Update scripts that use it.**

`${cloudinit-url}` is the original single cloud-init URL. Each consumer now has a separate prefix:
tenant instances, DPUs being provisioned, and hosts running the discovery OS. The prefix identifies
the consumer without requiring the service to infer it from ambiguous data.

`${cloudinit-url}` remains an alias for `${tenant-cloudinit-url}` and continues to work unchanged, so
existing scripts keep booting. This alias is deprecated. Scripts referencing it should move to
`${tenant-cloudinit-url}`; the substitution is the only change required.
