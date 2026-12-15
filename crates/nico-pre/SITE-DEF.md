# The site definition (`site-def.yaml`)

One file per NICo site, written by the Infrastructure Provider, read only by `nico-pre`.
`setup.sh`, the ISO builder and `nico-api` never read it. It states what the provider intends
(the decisions), where the configuration files the NICo tooling does read live (the
collaterals), and the plan values the checks compare those files against. It never carries a
secret value, only the source of one.

Validate it with `nico-pre validate --site-def <path>`; every checklist runs the same gate first.
Unknown keys anywhere are errors. Key names are camelCase. Paths are relative to the file.

Schema version: `schemaVersion: 1`. Source of truth: `src/sitedef.rs` (types) and
`src/gate.rs` (invariants); this page follows them and is checked against the two examples.

## Writing one

`(set -o noclobber; nico-pre site-def --template > site-def.yaml)` writes the whole file:
every key in order with its meaning beside it, the `decisions` section from the register,
`REQUIRED` where a value is due and optional keys commented out; the subshell's `noclobber`
refuses to overwrite a file that exists. `nico-pre validate` refuses a file that still carries
`REQUIRED` and names the keys. `(set -o noclobber; nico-pre site-def --template --site-def
site-def.yaml > site-def.new.yaml)` carries an existing file's values into a fresh template,
for a schema that has grown since the file was written, and writes `REQUIRED` for a key the
file lacks. Write to a new file: with the same name on both sides the shell truncates the file
before `nico-pre` reads it. Keep the original until the new file validates. A run that fails
(a wrong `--site-def` path, a file that is not YAML) leaves the empty output file behind, which
`noclobber` then refuses to overwrite: delete it before retrying. A decision the
register has renamed is carried under its old id and marked `not an entry of the register`,
with the new id written as `REQUIRED`: move the answer to the new id and delete the old line
before validating (the register's `decisions.yaml` lists every current id). An option the
register has renamed is carried as written and fails the gate as a value the entry does not
offer: write the current short name (`registry-host: None` of an older file becomes
`provider-run-registry-host: Not applicable`; `nico-pre decisions` lists every entry's
options). A derived entry the file left to the collaterals stays a comment carrying its
default; only an uncommented line is a stated value or a pin. The keys are documented below.

`nico-pre site-def --fill site-def.yaml` (experimental) needs a terminal on stdin, and exits
with an error when stdin is a pipe or a file. It asks for every `REQUIRED` at the
prompt, in file order, and writes each answer to the file as it is given: the key's meaning from
its own comment, for a decision the numbered options with the recommendation and what each is
checked by. At a decision Enter takes the recommended option, or the code's default when there is no
recommendation (at a derived decision the template carries as a comment, that pins it), and at any
other key it leaves the value for later; `s` leaves any key for later; `?` prints more about the key
(for a decision, its register notes in `register/notes.md` and where its value is read from; for any
other key, its `SITE-DEF.md` entry), `b` returns to the previous key and shows the answer it had,
which Enter keeps and anything else replaces (before the first answer of a run, `b` steps back
through the values the file already has), `q` stops the questions, and Ctrl-C quits with every
answer so far saved. A key whose value is a list of plain values, such as the DNS and NTP VIPs, takes the whole
list at one prompt, written `10.10.126.195, 10.10.126.196` or in brackets. Values inside other
lists and flow maps (the hosts, the pools) are answered one placeholder at a time; adding or
removing repeated host or pool records is done by hand in the file, outside `--fill`. A
file that does not exist yet is written from the template first, after the question `Create it from
the template? [y/N]` (anything but `y` or `yes` writes nothing and exits 3, so a mistyped name stops
there); a file written against an older
schema, one that never mentions a required key or a stated decision the rules do not imply, is
re-templated in place first, its values kept, so the keys and decisions it never mentioned appear
and newly required ones are asked. Its comments and layout become the template's, and the
original is kept beside it as `<file>.before-refresh`. A complete file that leaves out only
optional keys, derived decisions or implied ones is not touched. At the end, and after every
`validate` text report, an "Assumed, not failures" block lists what the file leaves to defaults and rules: the
optional keys absent, and the stated decisions left to the rules. `--fill` writes the file only;
validating it is the separate `nico-pre validate --site-def <file>` step, which it names at the
end.

## Top level

| Key | Required | Type | Read by | Meaning |
|---|---|---|---|---|
| `schemaVersion` | yes | integer, `1` | gate | Schema generation of this file. |
| `site` | yes | table | every checklist | Identity of the site. |
| `collaterals` | yes | table | `config`, later checklists | Paths of the files NICo's tooling reads. |
| `results` | yes | path | every checklist | Output directory; the only path the tool writes to, one JSON result per checklist and run. |
| `decisions` | no, see below | table | gate, every checklist | One key per register entry; selects which checks run. |
| `hosts` | yes | table | `build`, `stage`, `host`, `fabric` | The utility hosts and the site controllers. |
| `network` | yes | table | `config`, `fabric`, `platform` | The network plan. |
| `counts` | yes | table | `config` | Fleet size for sizing checks. |
| `fleet` | no | table | `host`, `ingest` | What NICo will manage; selects BIOS profiles, firmware pins, seed entries. |
| `versions` | yes | table | `build`, `stage`, `install` | Release tags the artifacts must match. |
| `credentials` | no | table | `ingest` | Site-wide credentials by source. |
| `setup` | yes | table | `config`, `platform`, `install` | The `setup.sh` command line and environment the provider will run. |

## `site`

| Key | Required | Type | Meaning |
|---|---|---|---|
| `name` | yes | string | Site name: letters, digits, `.`, `_`, `-`, starting with a letter or digit, as setup.sh accepts it (`NICO_SITE_NAME`); appears in every result file. |
| `datacenter` | yes | string | Datacenter the site belongs to. |
| `dnsZone` | yes | DNS name | The site's DNS zone: dot-separated labels of letters, digits and hyphens, 1 to 63 characters each, none starting or ending with a hyphen, 253 characters in all at most. |
| `apiHostname` | yes | DNS name | External name of the Core API, a DNS name under the same rules as `dnsZone`; must resolve to the API VIP. |
| `uuidSource` | yes | `setup` or a UUID | Who mints the site UUID: `setup` lets setup.sh mint and seed it; a UUID is the fixed value a site already has (REST records it). The older `"fixed: <uuid>"` spelling, quoted, is still read. |
| `description` | no | string | Free text, never checked. |

## `collaterals`

| Key | Required | Meaning |
|---|---|---|
| `cpDpuSiteYaml` | only with a control-plane DPU | `scripts/control-plane-dpu` site yaml the ISO builder reads. Omit when `dpu-in-the-site-controllers` is `no DPU`. |
| `helmPrereqsValues` | yes | `helm-prereqs/values.yaml` for the site. |
| `coreValues` | yes | The Core values file (`values/nico-core.yaml`); carries the NICo TOML under `nicoApiSiteConfig`. |
| `restValues` | yes | The REST values file (`values/nico-rest.yaml`). |
| `siteAgentValues` | yes | The site-agent values file. |
| `metallbConfig` | only when a MetalLB file exists | The MetalLB configuration passed with `--metallb-config`: a manifest file or a kustomize directory. Omit when another tool renders MetalLB; the MetalLB checks then skip. |
| `expectedMachines` | from step 7 | The expected-machines file the ingestion checklist reads. |

## `decisions`

One key per decision in the register, value the option's **short name**, case-insensitive.
`nico-pre decisions` lists the register with the short names; `nico-pre decisions --template`
writes this section with every stated entry marked `REQUIRED` and every derived entry
commented out with its default.

- **Stated** entries have no collateral that records them and must be present unless a rule
  implies them: `staging-host`, `external-registry-access`, `build-host`,
  `dpu-in-the-site-controllers`, `managed-host-boot-paths`.
- **Derived** entries are read from the collaterals by the `config` checklist; stating one pins it,
  and a collateral that contradicts the pin is a failure. The template writes them commented
  out, which is no pin; uncomment the line to pin the value.
- **Any of** entries take a YAML list of short names; `[]` means nothing ticked. They are
  `managed-host-boot-paths`, `managed-host-dpu-generation`, `custom-pxe-and-http-boot-url`,
  `key-wrapping-for-the-postgres-store`, `certificate-issuance-overrides`,
  `autonomous-bmc-and-uefi-credential-rotation`, `optional-components`. A list given to any other entry
  is an error, as is `Not applicable` beside an option that applies.
- Implication rules fill in what a stated answer implies (an air-gapped staging host implies
  `external-registry-access: Not applicable`); a stated value that contradicts an implication,
  and any pair the register declares exclusive, fails the gate and names both values.

## `hosts`

| Key | Required | Type | Meaning |
|---|---|---|---|
| `jumphost` | no | `{name?, address}` | The jumphost of an air-gapped site. |
| `stagingHost` | yes | `{address, sshUser?}` | Where setup.sh runs. |
| `buildHost` | no | `{address}` | Where the ISO and the images are built; outside the site when air-gapped. |
| `registryHost` | no | `{url, caSource?}` | The provider registry; `caSource` names where its CA is read from (`file:`, never the key). |
| `bmcProbeHost` | no | IP address | A host in the BMC segment that runs the probe container. |
| `probeHosts` | no | `{admin?, hostInband?}` | Vantage points for the `fabric` checks on segments no utility host sits on, before the controllers are up: `admin` (IP on the admin segment), `hostInband` (list of `{name, address}`, one per `network.segments.hostInband` entry, by its `name`). Without them the DNS, NTP, MTU and DHCP checks for those segments are deferred. |
| `siteControllers` | yes | list | One entry per site controller, see below. |

Each site controller: `hostName` (unique), `hostSerial` (unique), `model` (selects the HCL
firmware pins), `nodeId` (from 1, no gaps), `bmc` (IP), `dpuBmc` (IP, with a DPU), `p0Mac`
(parsable MAC, with a DPU), `torPeers` (`[{address, asn}]`, plain-NIC controllers only, since
MetalLB then peers with the ToRs directly), `dpuSsh` (`{address, user?}`, optional: the
control-plane DPU's OS over its OOB address, so the `fabric` checks can read FRR and LLDP on it;
without it those checks run only from media on the controller), `uplinks` (optional list of
`{port, tor, torPort?}`: the local port, the ToR's LLDP system name and port id, what
`fabric.uplinks.lldp` compares with; without it the check only counts neighbours).

## `network`

| Key | Required | Type | Meaning |
|---|---|---|---|
| `datacenterAsn` | yes | u32 | The fabric's ASN. |
| `bgpAsnStart`, `bgpAsnEnd` | yes | u32 | The site's BGP ASN range, one block. By convention MetalLB advertises from `bgpAsnStart`, site controller `nodeId` *i* peers as `bgpAsnStart + i`, and the rest is the per-DPU pool (`[pools.fnn-asn]`). Must not contain `datacenterAsn` and must leave at least one ASN for DPUs. |
| `asnLayout` | no | table | Overrides for a site that did not follow the convention: `siteControllerRoutes` (the MetalLB ASN) and `siteControllers` (`nodeId` to ASN). Each key is optional; the convention stands for what is absent. Overridden ASNs inside the range are carved out of the per-DPU pool; outside it they are simply recorded. With a control-plane DPU, a `siteControllers` override has to equal what the ISO builder renders (`bgpAsnStart` + the node's position), since the builder takes no override; `config.sitedef.agreement` fails one that differs. |
| `siteControllerMtuSize` | yes | u32 | MTU of the site controller uplinks. |
| `forgeControlPlanePrefix` | yes | prefix | Control-plane /31s to the DPUs. |
| `forgeServiceVipPrefix` | yes | prefix | The IPv4 service VIP pool, the one the ISO builder takes and the control-plane DPUs advertise. |
| `forgeServiceVipPrefixV6` | no | prefix | The IPv6 service VIP pool, stated only when a Service takes an IPv6 VIP (`serviceVips.dhcpV6`, an IPv6 MetalLB pool). The control-plane DPU yaml has no counterpart; `config.consistency.pools` sizes it for the relay VIP and `config.consistency.prefixes` puts it in the overlap matrix. |
| `forgeDpuLoopbackPrefix` | yes | prefix | DPU loopbacks. |
| `forgeOverlayPrefixes` | yes | list of prefixes | Tenant overlay space. |
| `segments` | yes | table | `admin` (`{prefix, gateway, mtu}`) and `controlPlaneOob` (a list of them: one when the site controllers and their DPUs share a prefix, else one per controller, or separate prefixes for the host BMCs, the DPU BMCs and the DPU OOB addresses; a row names each by its prefix, `controlPlaneOob[10.10.249.48/28]`, when there are several), `managedHostBmc` (list, each with `switchName`), `hostInband` (list, each with `name`). Gateways must lie inside their prefix. |
| `kubernetes` | yes | `{podCidr, serviceCidr, apiVip}` | The cluster's CIDRs and API VIP. |
| `nameServer` | yes | IP | Upstream resolver. |
| `unboundForwardAddresses` | no | list of IPs | Forwarders of the built-in unbound. |
| `ntpServers` | yes | list of IPs | Site NTP. |
| `pathMtu` | yes | u32 | Path MTU the segments must respect. |
| `defaultRoute` | no | `bgp` or `static` | How the site controllers and DPUs get their default route; `fabric.default-route` checks the stated mechanism, and skips when absent. |
| `pools` | yes | `{vlan, vni, externalVpcVni?, dpuLoopback?}` | `vlan`, `vni`, `externalVpcVni` are `{start, end}` with start at or below end. `dpuLoopback` is the managed DPUs' loopback pool as the TOML's `[pools.lo-ip]` spells it, `{prefix}` or `{ranges: [{start, end}]}`, never both, IPv4 only (`[pools.lo-ip]` is Core's IPv4 pool; IPv6 loopbacks are `[pools.lo-ip-v6]`), and must not hand out a control-plane DPU's loopback (the first N addresses of `forgeDpuLoopbackPrefix`); compared with the TOML. It is the one planned network allowed to overlap another: it may lie inside `forgeDpuLoopbackPrefix` (plain-NIC controllers take no loopbacks from it) as long as it hands out none of those N addresses; against every other planned prefix the no-overlap rule holds. |
| `fnn` | no | table | `controlPlaneVni`, `adminVpcVni?`, `vpcVrfLoopbackPrefix`, `poolsVpcVni` (list of ranges), `routeTargets` (name to number). `vpcVrfLoopbackPrefix` is overlay-private: the control-plane DPUs take its first addresses, the TOML's `[pools.vpc-dpu-lo]` the rest, one per DPU and VPC once `use_vpc_vrf_loopback` is on; fewer left than `counts.dpus` warns, so a /16 is the sensible size. |
| `denyPrefixes` | no | list of prefixes | Pin of a derived value; a collateral that contradicts it fails. |
| `serviceVips` | yes | `{api, dhcp, dns, ntp, pxe, sshConsole, unbound?, dhcpV6?}` | The VIPs of the Services this table names, as the Core values pin them (not every LoadBalancer Service setup.sh deploys: the DPF cluster VIP is `setup.env.NICO_DPF_DPU_CLUSTER_VIP`, and any other key here is refused): `dns` and `ntp` are lists with one address per pod; `unbound` is omitted only with the resolver decision External DNS; `dhcpV6` stated exactly when the DHCPv6 relay is enabled (`nico-dhcp.dhcp.v6Enabled` and `v6ExternalService.enabled` both true) and omitted otherwise. Each inside the service VIP prefix of its family (`forgeServiceVipPrefix`, `forgeServiceVipPrefixV6` for `dhcpV6`), all distinct; each is compared with its Service's `loadBalancerIPs` annotation. |

Every prefix in this table must be aligned to its mask and no two may overlap, except
`denyPrefixes`: they are aggregates that cover planned prefixes by design, so they are checked
for alignment only.

## `counts`, `fleet`, `versions`, `credentials`, `setup`

- `counts`: `hosts`, `dpus`, `tenants`, `racks`, all integers; size the prefixes, pools and
  Postgres against them.
- `fleet`: `hosts` is a list of `{model, gpu?, count}`; `dpu` is `{model, generation}`.
- `versions`: `infraController` (release tag of the checkout and the Core image), `nicoRest`,
  `kubernetesBaseline` required; `nvRms`, `docaPlatform`, `bfb`, `doca`, `hbn`, `bootArtifacts` (the tag of
  nico-pxe's `bootArtifactContainers` images, compared with the Core values) optional.
- `credentials`: `bmcRoot` required when present, `uefi` optional; each is a secret source
  `{from: env|file|vault, path?, name?}`. Never the value.
- `setup`: `command` is the `setup.sh` command line the provider will run; `env` maps each
  variable to a plain string or to a secret source table such as `{from: env}`.
  The switches are read from the simple command that runs `setup.sh`: the script as the program,
  or behind a wrapper (`env`, `sudo`, `nohup`, `time`, `timeout`, an interpreter, `bash -c '…'`
  included) and its
  options, with assignments before either, after any `cd … &&`. A command that merely names it (`test -x ./setup.sh &&`) is not
  it; when no command qualifies, the first one naming it is read. A line that does not run
  `setup.sh` (a developer site deployed by other scripts) makes no decision and is not compared. A word setup.sh does not accept fails the check, as
  setup.sh itself exits on it, and a component control (`NICO_SKIP_*`, `NICO_INSTALL_*`,
  `WITH_OBSERVABILITY`, `NICO_INSTALL_CONTOUR`) given as a `{from: …}` secret cannot be checked
  and fails the check unless a switch decides it.

## Examples

- `examples/site-def.yaml`: an illustrative air-gapped site with three site controllers
  carrying BF3 DPUs.

It passes `nico-pre validate`; the crate's tests splice broken values into it and assert the
gate names the offending check.
