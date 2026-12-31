# nvidia.infra_controller Ansible Collection

This collection provides Ansible modules for managing NVIDIA Infra Controller (NICo)
resources — hardware inventory, provisioning, power control, IP allocation, and more.

## Requirements

- Ansible Core 2.14+
- Python 3.9+

## Installation

Install the published collection from Ansible Galaxy:

```bash
ansible-galaxy collection install nvidia.infra_controller
```

See the [collection getting-started guide](https://docs.nvidia.com/infra-controller/documentation/automation/ansible-collection/getting-started)
for the pre-release installation path and authentication details.

## Authentication

Each module accepts `api_url`, `api_token`, `org`, and `api_path_prefix` parameters, or reads
them from the `NVIDIA_NICO_API_URL`, `NVIDIA_NICO_API_TOKEN`, `NVIDIA_NICO_ORG`, and
`NVIDIA_NICO_API_PATH_PREFIX` environment variables. `api_path_prefix` defaults to `nico`;
set it when a proxy serves the REST API under a different prefix.

Environment variables are read from the environment of the host the task runs on. Variables
exported only on the controller do not reach tasks targeting remote hosts — run the task on
`localhost` (`hosts: localhost` or `delegate_to: localhost`), or pass the parameters
explicitly instead.

## Inventory

The `nvidia.infra_controller.nico` inventory plugin turns NICo instances into inventory
hosts. It authenticates like the modules (same parameters and `NVIDIA_NICO_*` environment
variables) and exposes each instance's fields as snake_case host variables, including
`interfaces` (with `id`, `mac_address`, `ip_addresses`, `device`, `subnet_id`, `is_physical`).
The plugin derives nothing beyond the API payload: consumers define their own mappings
with `compose`. For example, an interface-ID-to-MAC map — interfaces can share a device
name and can carry a null `mac_address`, so key by the interface ID and drop the nulls:

```yaml
plugin: nvidia.infra_controller.nico
site_ids:
  - 550e8400-e29b-41d4-a716-446655440000
statuses:
  - Ready
compose:
  ansible_host: interfaces[0].ip_addresses[0]
  interface_macs: interfaces | selectattr('mac_address') | items2dict(key_name='id', value_name='mac_address')
keyed_groups:
  - key: site_id
    prefix: nico_site
groups:
  assigned_hosts: machine_id is not none
```

The `assigned_hosts` group selects assigned instances — the condition tests assignment,
not hardware type. Note that `compose` values are bare Jinja expressions — ansible-core
2.19 and later reject `{{ }}` delimiters there.

By default, each host uses the Instance name; set `host_name: id` to use the Instance ID.
For `ansible_host`, the plugin looks for an IPv4 address on physical interfaces first,
then on the remaining interfaces (`address_family: ipv6` selects IPv6; `compose` overrides
the choice). If no address matches, `ansible_host` stays unset. The plugin creates
`nico_site_<id>`, `nico_tenant_<id>`, `nico_instance_type_<id>`, and `nico_status_<status>`
groups for the fields that have values; group names are lowercase with underscores in
place of hyphens and capitals (Ready instances join `nico_status_ready`). For custom
mappings and grouping, use `compose`, `groups`, and `keyed_groups` — the standard
constructed-inventory options. Set `include_machine_facts: true` to expose the Machine
record under the `machine` host variable; this adds one request per distinct Machine
associated with the selected instances.

The `cache` options cache inventory responses. Use a private cache: responses can include
user data and hardware facts, and assignments can change while an entry is valid. To see
current assignments — for example before pre-provisioning work — run with `cache: false`
in the source (or let `cache_timeout` expire); `ansible-inventory --flush-cache` clears
host facts, not this cache.

### Machines without instances

Set `include_machines: true` to also expose Machines that have no Instance as inventory
hosts, for hardware automation (firmware, BMC and BIOS configuration) before provisioning.
Set `include_machines: true` on the same source: the instance list requires a Tenant
Admin role, which Provider-only orgs do not have, and a machine-only inventory has no use
for the instances:

To list Machines, use a Provider Admin or Viewer for the Provider that owns the Site, or
a Tenant Admin with Targeted Instance Creation enabled for that Site. A Tenant Admin can
fetch the Machine backing their own Instance with `include_machine_facts` even without
that listing permission. Access to health and serial number fields can be restricted.

For a machine-only inventory, set `include_instances: false` to skip the Instance list,
which requires a Tenant Admin role:

```yaml
plugin: nvidia.infra_controller.nico
include_machines: true
include_instances: false
```

Machine host variables are the Machine payload in snake_case, including `machine_interfaces`
(with `hostname`, `mac_address`, `ip_addresses`, `is_primary`, `subnet_id`). `ansible_host`
defaults to the first IPv4 address on a primary interface, and machine hosts join the
`nico_site_<id>` and `nico_machine_status_<status>` groups (machine statuses group
separately from instance statuses; unattached Machines carry no Tenant, so there is no
machine Tenant group). Target `nico_machine_status_<status>` for machine-only playbooks —
`keyed_groups` on `status` would also match live Instance hosts. Machines backing an
Instance are not emitted again — they are reachable through their instance host.
`site_ids` scopes machines API-side like instances; other instance filters do not apply,
so machine-side selection is done with `compose`, `groups`, and `keyed_groups`. Hosts are
named after the machine hostname, falling back to the serial number and then the ID (or
the ID alone when the name is already taken by an instance host).

## Documentation

See the [NICo documentation](https://docs.nvidia.com/infra-controller/) for full module
reference and getting-started guides.
