# Changelog

## Unreleased

### Major Changes

- Initial release of the `nvidia.infra_controller` Ansible collection.
- Modules auto-generated from the NICo OpenAPI specification covering
  hardware inventory, provisioning, power control, IP allocation, VPCs,
  networking, BMC/UEFI credentials, SSH keys, and instance lifecycle.
- `nvidia.infra_controller.nico` inventory plugin: NICo instances as
  inventory hosts, with API-side scoping (site, VPC, instance type,
  status), constructed-inventory options (`compose`, `groups`,
  `keyed_groups`), and inventory caching. The plugin exposes the API
  payload only; consumers define derived mappings with `compose`.
  Machines without an Instance can be exposed as hosts too
  (`include_machines`) for hardware automation before provisioning; set
  `include_instances: false` for a machine-only inventory.

### New Modules

See the [Module Reference](https://docs.nvidia.com/infra-controller/documentation/automation/ansible-collection/module-reference/module-index)
for the full list. All modules follow the same authentication pattern using
`api_url`, `api_token`, `org`, and `api_path_prefix` parameters (or their
`NVIDIA_NICO_*` environment variable equivalents).
