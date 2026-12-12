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
`interfaces` (with `mac_address`, `ip_addresses`, `device`, `subnet_id`, `is_physical`).
The plugin derives nothing beyond the API payload: consumers define their own mappings
with `compose`. For example, a device-to-MAC mapping:

```yaml
plugin: nvidia.infra_controller.nico
site_ids:
  - 550e8400-e29b-41d4-a716-446655440000
statuses:
  - Ready
compose:
  ansible_host: interfaces[0].ip_addresses[0]
  interface_macs: interfaces | selectattr('mac_address', 'defined') | selectattr('device', 'defined') | items2dict(key_name='device', value_name='mac_address')
keyed_groups:
  - key: site_id
    prefix: nico_site
groups:
  gpu_hosts: machine_id is not none
```

Note that `compose` values are bare Jinja expressions — ansible-core 2.19 and later
reject `{{ }}` delimiters there.

Hosts are named after the instance name (`host_name: id` uses the instance ID instead) and
`ansible_host` defaults to the first IPv4 address on a physical interface (`address_family:
ipv6` switches families; `compose` overrides both). Every host joins `nico_site_<id>`,
`nico_tenant_<id>`, `nico_instance_type_<id>`, and `nico_status_<status>` groups, with
`compose`, `groups`, and `keyed_groups` available for custom mapping and grouping — the
standard constructed-inventory options. The plugin supports inventory caching through the
usual `cache` options. Set `include_machine_facts: true` to fetch each instance's physical
Machine record under the `machine` host variable (one extra API request per instance).

### Machines without instances

Set `include_machines: true` to also expose Machines that have no Instance as inventory
hosts, for hardware automation (firmware, BMC and BIOS configuration) before provisioning:

```yaml
plugin: nvidia.infra_controller.nico
include_machines: true
keyed_groups:
  - key: status
    prefix: nico_machine
```

Machine host variables are the Machine payload in snake_case, including `machine_interfaces`
(with `hostname`, `mac_address`, `ip_addresses`, `is_primary`, `subnet_id`). `ansible_host`
defaults to the first IPv4 address on a primary interface, and machine hosts join the
`nico_site_<id>`, `nico_tenant_<id>`, and `nico_machine_status_<status>` groups (machine
statuses group separately from instance statuses). Machines backing an Instance are not
emitted again — they are reachable through their instance host. `site_ids` scopes machines
API-side like instances; other instance filters do not apply, so machine-side selection is
done with `compose`, `groups`, and `keyed_groups`. Hosts are named after the machine hostname,
falling back to the serial number and then the ID (or the ID alone when the name is already
taken by an instance host).

## Documentation

See the [NICo documentation](https://docs.nvidia.com/infra-controller/) for full module
reference and getting-started guides.
