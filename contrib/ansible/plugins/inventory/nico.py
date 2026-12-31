# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

from __future__ import absolute_import, division, print_function
__metaclass__ = type

DOCUMENTATION = r'''
    name: nico
    author:
      - NVIDIA CORPORATION (@nvidia)
    short_description: NICo bare-metal instance inventory source
    description:
      - Fetches instances from the NVIDIA Infra Controller (NICo) REST API and exposes them as inventory hosts.
      - Each instance becomes a host whose variables are the instance fields converted to snake_case
        (for example C(siteId) becomes C(site_id), C(machineId) becomes C(machine_id)).
      - Every network interface is available under C(interfaces), with C(mac_address), C(ip_addresses),
        C(device), C(subnet_id), and C(is_physical) fields.
      - Machines without an Instance can be exposed as hosts too, for hardware automation before
        provisioning; see O(include_machines).
      - Supports the standard constructed-inventory options (O(compose), O(groups),
        O(keyed_groups)) for custom variable mappings and grouping, plus API-side
        filtering through O(site_ids), O(vpc_ids), O(instance_type_ids), O(statuses),
        and O(query).
    options:
      plugin:
        description: token that ensures this is a source file for the nvidia.infra_controller.nico plugin.
        required: true
        choices:
          - nvidia.infra_controller.nico
          - nico
      api_url:
        description:
          - Base URL of the NICo REST API.
          - Can also be set via the C(NVIDIA_NICO_API_URL) environment variable.
        type: str
        required: true
        env:
          - name: NVIDIA_NICO_API_URL
      api_token:
        description:
          - Bearer token for authentication. Treated as a secret and never logged or cached.
          - Can also be set via the C(NVIDIA_NICO_API_TOKEN) environment variable.
        type: str
        required: true
        env:
          - name: NVIDIA_NICO_API_TOKEN
      org:
        description:
          - Organization name.
          - Can also be set via the C(NVIDIA_NICO_ORG) environment variable.
        type: str
        required: true
        env:
          - name: NVIDIA_NICO_ORG
      api_path_prefix:
        description:
          - API path prefix used when the REST API is reached through a site proxy.
          - Can also be set via the C(NVIDIA_NICO_API_PATH_PREFIX) environment variable.
        type: str
        default: nico
        env:
          - name: NVIDIA_NICO_API_PATH_PREFIX
      site_ids:
        description: Restrict inventory to instances in these NICo Sites.
        type: list
        elements: str
      vpc_ids:
        description:
          - Restrict inventory to instances attached to these VPCs.
          - The API matches an Instance through its primary VPC, any interface's VPC, or an
            interface's VPC prefix. Behind a site proxy (O(api_path_prefix) other than V(nico)),
            VPC prefixes are matched through the payload's C(secondaryVpcIds); a prefix
            attachment missing from that field is not matched there.
        type: list
        elements: str
      instance_type_ids:
        description: Restrict inventory to instances of these instance types.
        type: list
        elements: str
      operating_system_ids:
        description: Restrict inventory to instances with these operating systems installed.
        type: list
        elements: str
      network_security_group_ids:
        description:
          - Restrict inventory to instances with one of these Network Security Groups
            attached directly. Groups inherited from a VPC do not match this filter.
        type: list
        elements: str
      statuses:
        description:
          - Restrict inventory to instances in these statuses.
          - Defaults to V(Ready) so that only instances with a provisioned network are returned.
          - Set to an empty list to include every status.
        type: list
        elements: str
        default:
          - Ready
      query:
        description:
          - Free-text search applied across name, description, status, and labels.
          - Behind a site proxy (O(api_path_prefix) other than V(nico)) the search runs
            client-side as an approximation of the server's predicate; full-text operator
            syntax (C(|), C(&), C(!)) is not supported there.
        type: str
      address_family:
        description:
          - IP family used to pick the default C(ansible_host) from the instance's interfaces.
          - The first matching address of the requested family wins, preferring physical interfaces.
          - Override entirely with O(compose); for example, map C(ansible_host) from a specific entry of C(interfaces).
        type: str
        choices:
          - ipv4
          - ipv6
        default: ipv4
      host_name:
        description:
          - Instance field used as the inventory host name. Falls back to the instance ID when
            the chosen field is empty.
        type: str
        choices:
          - name
          - id
        default: name
      include_instances:
        description:
          - Fetch instances and expose them as inventory hosts; the default.
          - Set to V(false) with O(include_machines) for pre-provisioning hardware
            automation. The instance list requires a Tenant Admin role and an org with
            a Tenant, which Provider-only orgs do not have, and a machine-only
            inventory has no use for the instances. O(include_machine_facts) is skipped
            with it, since it fetches per-instance data.
        type: bool
        default: true
      include_machine_facts:
        description:
          - Fetch the physical Machine record for each instance and expose it under the C(machine)
            host variable (health, vendor, product name, serial number, and related hardware facts).
          - Requires one additional API request per instance; disabled by default.
        type: bool
        default: false
      include_machines:
        description:
          - Also expose Machines that have no Instance as inventory hosts, for hardware
            automation (firmware, BMC and BIOS configuration) before provisioning.
          - Machines backing an Instance are not emitted again; they are reachable through
            their instance host, see O(include_machine_facts).
          - Machine host variables are the Machine payload in snake_case, with
            C(machine_interfaces) (C(mac_address), C(ip_addresses), C(hostname),
            C(is_primary)) available for addressing.
          - Listing Machines requires a Provider Admin or Viewer for the Provider that owns
            the Site, or a Tenant Admin with Targeted Instance Creation enabled for that
            Site. A Tenant Admin can still fetch the Machine backing their own Instance
            through O(include_machine_facts) without that listing permission. Access to
            health and serial number fields can be restricted independently.
          - O(site_ids) scopes machines to those Sites (one paginated request per Site in
            direct mode; a response-field filter behind a site proxy), and unattached
            machines are identified by their C(instanceId).
          - The default C(ansible_host) is the first address of the requested family on
            C(machine_interfaces), preferring primary interfaces, then the remaining
            interfaces.
          - Machine hosts join the C(nico_site_<id>) and C(nico_machine_status_<status>)
            groups; Machines never carry a Tenant, so there is no machine Tenant group.
        type: bool
        default: false
    extends_documentation_fragment:
      - ansible.builtin.constructed
      - ansible.builtin.inventory_cache
'''

EXAMPLES = r'''
---
# Minimal source: auth via environment variables
# (NVIDIA_NICO_API_URL, NVIDIA_NICO_API_TOKEN, NVIDIA_NICO_ORG)
plugin: nvidia.infra_controller.nico

---
# Explicit auth and API-side scoping
plugin: nvidia.infra_controller.nico
api_url: https://api.nico.nvidia.com
org: my-org
site_ids:
  - 550e8400-e29b-41d4-a716-446655440000
statuses:
  - Ready

---
# Custom variable mapping, grouping, and selection
plugin: nvidia.infra_controller.nico
compose:
  ansible_host: interfaces[0].ip_addresses[0]
  nico_region: site_id
keyed_groups:
  - key: site_id
    prefix: nico_site
  - key: status
    prefix: nico_state
groups:
  assigned_hosts: machine_id is not none
strict: false

---
# Hardware automation on machines that have no Instance yet. The instance
# list requires a Tenant Admin role, so Provider-only orgs must skip it.
plugin: nvidia.infra_controller.nico
include_machines: true
include_instances: false
'''

from ansible.errors import AnsibleError, AnsibleParserError
from ansible.module_utils.common.text.converters import to_native
from ansible.plugins.inventory import BaseInventoryPlugin, Constructable, Cacheable

from ansible_collections.nvidia.infra_controller.plugins.module_utils.client import NicoClient
from ansible_collections.nvidia.infra_controller.plugins.module_utils.common import camel_to_snake, convert_keys

# REST paths. ``{org}`` is resolved by NicoClient; ``{machineId}`` by the caller.
INSTANCE_LIST_PATH = '/v2/org/{org}/nico/instance'
MACHINE_LIST_PATH = '/v2/org/{org}/nico/machine'
MACHINE_ITEM_PATH = '/v2/org/{org}/nico/machine/{machineId}'

# Inventory options that translate into list-instance query parameters. Values
# must stay camelCase to match the API field names: NicoClient applies the
# same keys as client-side filters when running behind the site proxy, where
# query parameters cannot be forwarded.
OPTION_TO_QUERY = {
    'site_ids': 'siteId',
    'vpc_ids': 'vpcId',
    'instance_type_ids': 'instanceTypeId',
    'operating_system_ids': 'operatingSystemId',
    'network_security_group_ids': 'networkSecurityGroupId',
    'statuses': 'status',
}

# Options whose values are UUIDs. The direct API parses them
# case-insensitively, but the site proxy compares them as exact strings
# against the lowercase UUIDs in responses, so they are canonicalized to
# lowercase before use in either mode.
UUID_FILTER_OPTIONS = frozenset((
    'site_ids',
    'vpc_ids',
    'instance_type_ids',
    'operating_system_ids',
    'network_security_group_ids',
))


class _OptionsAdapter(object):
    """Minimal AnsibleModule stand-in so NicoClient can serve inventory.

    Inventory plugins have no AnsibleModule; NicoClient only needs the option
    dict and an error path. fail_json normally exits the process, which would
    kill the inventory parse loop, so it raises AnsibleError instead.
    """

    def __init__(self, options):
        self.params = options

    def fail_json(self, **kwargs):
        raise AnsibleError(to_native(kwargs.get('msg', 'NICo API client error')))


def canonicalize_uuid_filters(filters):
    """Return a copy of ``filters`` with UUID-valued options lowercased.

    UUIDs are case-insensitive as input (RFC 4122) and lowercase as the API
    returns them, but the site proxy's response-field equality is an exact
    string comparison — an uppercase spelling would silently drop every
    match behind a proxy. Malformed values pass through unchanged, so the
    direct API still rejects them.
    """
    canonical = dict(filters)
    for option in UUID_FILTER_OPTIONS:
        value = canonical.get(option)
        if value:
            values = value if isinstance(value, (list, tuple)) else [value]
            canonical[option] = [str(v).lower() for v in values]
    return canonical


def build_instance_query(filters):
    """Translate inventory filter options into list-instance query parameters.

    ``filters`` maps option names (site_ids, ...) to their configured values.
    Empty and absent filters are dropped; single values are normalized to
    one-element lists because the API takes repeated query parameters.
    """
    params = {}
    for option, api_name in sorted(OPTION_TO_QUERY.items()):
        value = filters.get(option)
        if not value:
            continue
        values = value if isinstance(value, (list, tuple)) else [value]
        params[api_name] = [str(v) for v in values]
    query = filters.get('query')
    if query:
        params['query'] = str(query)
    return params


def build_machine_query(site_id):
    """Build the list-machine query parameters for one Site.

    The machine handler reads a single C(siteId) and rejects C(hasInstance)
    without one, so multi-site requests are issued per Site by the caller and
    C(hasInstance=false) always travels with its C(siteId).
    """
    return {'siteId': str(site_id), 'hasInstance': 'false'}


def is_unattached(machine):
    """Return whether a Machine payload backs no Instance.

    The API expresses attachment through the C(instanceId) response field;
    C(hasInstance) exists only as a query parameter and cannot be filtered
    client-side through the site proxy, where list parameters become
    response-field equality filters.
    """
    return not machine.get('instanceId')


def matches_query(instance, query):
    """Apply the API's free-text search to one Instance, client-side.

    Mirrors the server-side predicate for the site proxy, where the C(query)
    parameter cannot be forwarded. The server trims the query and matches the
    trimmed whole string as a substring across name, status, description, and
    labels; when no term carries a full-text operator character
    (C(|), C(&), C(!)) it also full-text-matches the whitespace-separated
    terms as alternatives, across name, status, and labels only — the
    description is searched for the whole query, never for individual terms.
    This mirror applies both as case-insensitive substring matches across
    the same fields. The server's operator syntax is not supported behind
    the proxy: a query containing operator characters falls back to the
    whole-string match only.
    """
    trimmed = str(query).strip()
    if not trimmed:
        return True
    labels = instance.get('labels') or {}
    whole_haystacks = [
        instance.get('name'),
        instance.get('status'),
        instance.get('description'),
    ]
    whole_haystacks.extend(labels.keys())
    whole_haystacks.extend(str(v) for v in labels.values())
    term_haystacks = [
        instance.get('name'),
        instance.get('status'),
    ]
    term_haystacks.extend(labels.keys())
    term_haystacks.extend(str(v) for v in labels.values())
    if any(trimmed.lower() in str(h).lower() for h in whole_haystacks if h is not None):
        return True
    terms = trimmed.split()
    if any(any(c in term for c in '|&!') for term in terms):
        return False
    return any(
        term.lower() in str(h).lower()
        for term in terms
        for h in term_haystacks
        if h is not None
    )


def matches_vpc_ids(instance, vpc_ids):
    """Apply the API's VPC membership filter to one Instance, client-side.

    Mirrors the server-side predicate for the site proxy, where the C(vpcId)
    parameter would filter on the primary VPC alone: an Instance matches when
    its primary VPC, any interface's VPC, or any secondary VPC is requested.
    The API fills C(secondaryVpcIds) with interface VPCs and the VPCs behind
    interface VPC prefixes, both excluding the primary VPC. A prefix
    attachment missing from the payload (the API omits it when the prefix
    relation is not loaded) is not matched here.
    """
    ids = {str(v) for v in vpc_ids}
    vpcs = set()
    if instance.get('vpcId'):
        vpcs.add(str(instance['vpcId']))
    for vpc_id in instance.get('secondaryVpcIds') or []:
        vpcs.add(str(vpc_id))
    for interface in instance.get('interfaces') or []:
        if interface.get('vpcId'):
            vpcs.add(str(interface['vpcId']))
    return bool(vpcs & ids)


def shape_hostvars(instance, machine=None):
    """Convert an Instance payload into snake_case inventory host variables.

    Adds the ``machine`` nesting when a Machine payload is given. Everything
    else is the instance as the API returns it, converted to snake_case, so
    downstream consumers define their own mappings with O(compose).
    """
    hostvars = convert_keys(instance, camel_to_snake)
    if machine:
        hostvars['machine'] = convert_keys(machine, camel_to_snake)
    return hostvars


def select_address(instance, address_family='ipv4'):
    """Pick the default ansible_host address for an instance.

    Scans interfaces in order, physical first, and returns the first IP of
    the requested family. Returns None when the instance has no matching
    address, leaving ansible_host unset.
    """
    want_ipv6 = address_family == 'ipv6'
    interfaces = list(instance.get('interfaces') or [])
    interfaces.sort(key=lambda i: not i.get('isPhysical', False))
    for interface in interfaces:
        for address in interface.get('ipAddresses') or []:
            is_ipv6 = ':' in address
            if is_ipv6 == want_ipv6:
                return address
    return None


def select_machine_address(machine, address_family='ipv4'):
    """Pick the default ansible_host address for an unattached Machine.

    Scans C(machine_interfaces) in order, primary first, and returns the
    first IP of the requested family. Returns None when the Machine has no
    matching address, leaving ansible_host unset.
    """
    want_ipv6 = address_family == 'ipv6'
    interfaces = list(machine.get('machineInterfaces') or [])
    interfaces.sort(key=lambda i: not i.get('isPrimary', False))
    for interface in interfaces:
        for address in interface.get('ipAddresses') or []:
            is_ipv6 = ':' in address
            if is_ipv6 == want_ipv6:
                return address
    return None


def default_group_names(instance):
    """Return the site, tenant, instance type, and status group names.

    Groups use the ``nico_`` prefix so user-defined groups cannot collide.
    Fields that are absent or null are skipped. The names are sanitized to
    valid group characters (lowercase alphanumeric and underscore) by the
    caller, since statuses carry capitals and IDs carry dashes.
    """
    groups = []
    site_id = instance.get('siteId')
    tenant_id = instance.get('tenantId')
    instance_type_id = instance.get('instanceTypeId')
    status = instance.get('status')
    if site_id:
        groups.append('nico_site_%s' % site_id)
    if tenant_id:
        groups.append('nico_tenant_%s' % tenant_id)
    if instance_type_id:
        groups.append('nico_instance_type_%s' % instance_type_id)
    if status:
        groups.append('nico_status_%s' % status)
    return groups


def default_machine_group_names(machine):
    """Return the site and machine-status group names for a Machine.

    Machine status groups carry the C(nico_machine_status_> prefix so they
    stay distinct from the instance C(nico_status_> groups: the two status
    enums share value names with different meanings. Machines never carry a
    Tenant (the API populates C(tenantId) only alongside C(instanceId), on
    assigned machines), so there is no machine Tenant group.
    """
    groups = []
    site_id = machine.get('siteId')
    status = machine.get('status')
    if site_id:
        groups.append('nico_site_%s' % site_id)
    if status:
        groups.append('nico_machine_status_%s' % status)
    return groups


def machine_host_name(machine, host_name='name'):
    """Return the inventory host name for an unattached Machine.

    With the default O(host_name) of V(name), a Machine's hostname is used,
    falling back to the serial number and then the ID. The caller resolves
    collisions with instance host names by falling back to the machine ID.
    """
    if host_name == 'name':
        name = machine.get('hostname') or machine.get('serialNumber')
        return name or machine.get('id')
    return machine.get('id')


class InventoryModule(BaseInventoryPlugin, Constructable, Cacheable):
    """Dynamic inventory source for NICo instances."""

    NAME = 'nvidia.infra_controller.nico'

    def verify_file(self, path):
        """Accept readable YAML files, like ansible.builtin.auto and constructed.

        The C(plugin) key is validated by ansible.builtin.auto (which reads it
        through the DataLoader before dispatching) and by C(_read_config_data)
        when this plugin is selected directly. Re-parsing the file here with
        yaml.safe_load would reject Vault-encrypted sources, which the
        DataLoader handles transparently.
        """
        return super(InventoryModule, self).verify_file(path) and path.endswith(('.yml', '.yaml'))

    def parse(self, inventory, loader, path, cache=True):
        super(InventoryModule, self).parse(inventory, loader, path)
        self._read_config_data(path=path)

        try:
            self.load_cache_plugin()
        except Exception as e:
            raise AnsibleParserError('Unable to load the inventory cache plugin: %s' % to_native(e))

        cache_key = self.get_cache_key(path)
        cache_enabled = self.get_option('cache')
        # Reads honor the caller's refresh request; writes only need the
        # configured cache, so a refresh persists the fresh data instead of
        # leaving the previous entry in place until expiry.
        use_cache = cache and cache_enabled
        # The cache entry is only valid for the request that wrote it: the
        # optional fetches change what a complete entry contains, and the
        # filters and API scope change which records that fetch returns.
        # The token is deliberately excluded — it is a secret and never
        # cached. Values are JSON-safe so the comparison survives the
        # cache round-trip.
        fetch_options = dict(
            api_url=self.get_option('api_url'),
            org=self.get_option('org'),
            api_path_prefix=self.get_option('api_path_prefix'),
            site_ids=self.get_option('site_ids'),
            vpc_ids=self.get_option('vpc_ids'),
            instance_type_ids=self.get_option('instance_type_ids'),
            operating_system_ids=self.get_option('operating_system_ids'),
            network_security_group_ids=self.get_option('network_security_group_ids'),
            statuses=self.get_option('statuses'),
            query=self.get_option('query'),
            include_instances=self.get_option('include_instances'),
            include_machines=self.get_option('include_machines'),
            include_machine_facts=self.get_option('include_machine_facts'),
        )

        instances = None
        machines = {}
        unattached_machines = None
        include_machines = fetch_options['include_machines']
        if use_cache:
            try:
                cached = self.cache.get(cache_key)
            except Exception as e:  # pylint: disable=broad-except
                self.display.warning('Could not read inventory cache: %s' % to_native(e))
                cached = None
            if isinstance(cached, dict) and cached.get('options') == fetch_options:
                instances = cached.get('instances')
                machines = cached.get('machines') or {}
                if include_machines:
                    unattached_machines = cached.get('unattached_machines')

        if instances is None:
            instances, machines, unattached_machines = self._fetch()
            if cache_enabled:
                self.cache[cache_key] = {
                    'options': fetch_options,
                    'instances': instances,
                    'machines': machines,
                    'unattached_machines': unattached_machines,
                }
                self.update_cache_if_changed()

        self._populate(instances, machines, unattached_machines or [])

    def _make_client(self):
        options = dict(
            api_url=self.get_option('api_url'),
            api_token=self.get_option('api_token'),
            org=self.get_option('org'),
            api_path_prefix=self.get_option('api_path_prefix'),
        )
        return NicoClient(_OptionsAdapter(options))

    def _fetch(self):
        """Fetch instances, machine facts, and unattached machines from the NICo API."""
        client = self._make_client()
        filters = canonicalize_uuid_filters(dict(
            site_ids=self.get_option('site_ids'),
            vpc_ids=self.get_option('vpc_ids'),
            instance_type_ids=self.get_option('instance_type_ids'),
            operating_system_ids=self.get_option('operating_system_ids'),
            network_security_group_ids=self.get_option('network_security_group_ids'),
            statuses=self.get_option('statuses'),
            query=self.get_option('query'),
        ))
        # NicoClient applies list parameters as client-side response-field
        # equality filters behind the site proxy (where query parameters
        # cannot be forwarded), so parameters with no matching response
        # field must be handled by the plugin instead.
        direct_api = client.path_prefix == 'nico'

        params = build_instance_query(filters)
        query = filters.get('query')
        vpc_ids = filters.get('vpc_ids')
        if not direct_api:
            if query:
                params.pop('query', None)
            if vpc_ids:
                # The proxy's equality filter would match the primary VPC
                # only; the API's predicate also covers interface VPCs.
                params.pop('vpcId', None)
                self.display.warning(
                    'vpc_ids behind a site proxy matches prefix attachments only through '
                    'secondaryVpcIds; instances whose prefix VPC is missing from that '
                    'field are omitted from this inventory.'
                )

        instances = []
        if self.get_option('include_instances'):
            # The instance list requires a Tenant Admin role and an org with
            # a Tenant; Provider-only orgs run machine-only inventories.
            # require_complete: behind the proxy a partial response would
            # look like an empty inventory after client-side filtering.
            instances = client.list_all(
                INSTANCE_LIST_PATH, params=params or None, require_complete=True,
            ) or []
            if not direct_api:
                if query:
                    instances = [i for i in instances if matches_query(i, query)]
                if vpc_ids:
                    instances = [i for i in instances if matches_vpc_ids(i, vpc_ids)]

        machines = {}
        if instances and self.get_option('include_machine_facts'):
            for instance in instances:
                machine_id = instance.get('machineId')
                if machine_id and machine_id not in machines:
                    # NicoClient resolves {org} itself; only the machine ID is
                    # substituted here.
                    machines[machine_id] = client.get(MACHINE_ITEM_PATH.replace('{machineId}', machine_id)) or {}

        unattached_machines = []
        if self.get_option('include_machines'):
            unattached_machines = self._fetch_unattached_machines(client, filters, direct_api)
        return instances, machines, unattached_machines

    def _fetch_unattached_machines(self, client, filters, direct_api):
        """Fetch Machines that back no Instance.

        The machine handler takes a single C(siteId) and only accepts
        C(hasInstance) alongside one, so direct requests are issued per Site
        and filtered server-side. Unscoped direct requests, and every proxy
        request (where list parameters become response-field equality
        filters and C(hasInstance) is not a response field), fetch broadly
        and keep Machines with no C(instanceId).
        """
        site_ids = filters.get('site_ids') or []
        if direct_api and site_ids:
            machines = []
            # One request per distinct Site: a repeated site_ids entry would
            # duplicate every Machine in that Site.
            for site_id in dict.fromkeys(str(s) for s in site_ids):
                machines.extend(client.list_all(MACHINE_LIST_PATH, params=build_machine_query(site_id)) or [])
        else:
            params = None
            if not direct_api and site_ids:
                params = {'siteId': [str(s) for s in site_ids]}
            machines = client.list_all(MACHINE_LIST_PATH, params=params, require_complete=True) or []
        # The hasInstance=false filter applies at query time, but the
        # response is built afterwards: a Machine assigned in between comes
        # back with a populated instanceId (the API surfaces the assignment
        # rather than the stale selection). Filter on the response field so
        # only Machines that are still unattached become hosts.
        return [m for m in machines if is_unattached(m)]

    def _name_taken(self, hostname, object_id):
        """Return whether a host/group name is unavailable for this record.

        A name is taken when a group holds it, or when an existing host
        carries a different record ID: the same record selected by
        overlapping sources keeps merging into its existing host. A host
        with no ID (from another inventory source type) counts as taken,
        preserving the fail-loud fallback.
        """
        if hostname in self.inventory.groups:
            return True
        existing = self.inventory.hosts.get(hostname)
        return existing is not None and existing.vars.get('id') != object_id

    def _populate(self, instances, machines, unattached_machines):
        """Add hosts, host variables, default groups, and constructed groups."""
        address_family = self.get_option('address_family')
        host_name = self.get_option('host_name')
        strict = self.get_option('strict')
        compose = self.get_option('compose')
        composed_groups = self.get_option('groups')
        keyed_groups = self.get_option('keyed_groups')

        for instance in instances:
            hostvars = shape_hostvars(instance, machines.get(instance.get('machineId')))
            hostname = None
            if host_name == 'name':
                hostname = instance.get('name')
            hostname = hostname or instance.get('id')
            if not hostname:
                continue
            # Instance names are unique per tenant and Site, not globally.
            # Check the whole inventory, not just this source: a host of the
            # same name from another source may already exist. Reusing the
            # name for a different instance would silently overwrite its
            # variables and address — a play targeted at one Site could run
            # against a host in another. The same instance appearing in
            # overlapping sources keeps merging into one host.
            existing = self.inventory.hosts.get(hostname)
            if existing is not None:
                existing_id = existing.vars.get('id')
                if existing_id is not None and existing_id != instance.get('id'):
                    raise AnsibleParserError(
                        'Host name %r already belongs to another instance; instance '
                        'names are unique per Site, not globally. Set host_name: id '
                        'to disambiguate.' % hostname
                    )
            # set_variable resolves groups before hosts, so a host named
            # like a group (an instance named "all", for example) would
            # silently write its variables onto that group.
            if hostname in self.inventory.groups:
                raise AnsibleParserError(
                    'Instance host name %r collides with an inventory group name; its '
                    'variables would land on the group. Set host_name: id to disambiguate.' % hostname
                )
            host = self.inventory.add_host(hostname)
            for key, value in hostvars.items():
                self.inventory.set_variable(host, key, value)
            address = select_address(instance, address_family)
            if address:
                self.inventory.set_variable(host, 'ansible_host', address)
            for group in default_group_names(instance):
                # Group names must be lowercase alphanumeric/underscore:
                # statuses carry capitals and UUIDs carry dashes.
                group = self._sanitize_group_name(group).lower()
                # A host and a group cannot share a name: add_child would
                # resolve both to the group and fail with "can't add group
                # to itself". This catches a host named after a group that
                # is only created later, including its own status group.
                if group in self.inventory.hosts:
                    raise AnsibleParserError(
                        'Instance host name %r equals the derived group name %r; Ansible '
                        'cannot hold a host and a group with the same name. Set host_name: '
                        'id to disambiguate.' % (hostname, group)
                    )
                self.inventory.add_group(group)
                self.inventory.add_child(group, host)
            # Constructed features run last so O(compose) can override the
            # default ansible_host and the default groups.
            self._set_composite_vars(compose, hostvars, host, strict=strict)
            self._add_host_to_composed_groups(composed_groups, hostvars, host, strict=strict)
            self._add_host_to_keyed_groups(keyed_groups, hostvars, host, strict=strict)

        for machine in unattached_machines:
            hostname = machine_host_name(machine, host_name)
            machine_id = machine.get('id')
            # A Machine can share its hostname with an instance host (the
            # name is reassigned at provisioning) or with a group name, where
            # set_variable would write onto the group; fall back to the
            # machine ID so neither can happen. The same Machine selected by
            # overlapping sources keeps merging into one host.
            if self._name_taken(hostname, machine_id):
                hostname = machine_id
            if not hostname:
                continue
            if self._name_taken(hostname, machine_id):
                raise AnsibleParserError(
                    'Machine %r resolves to host name %r, which is already taken; '
                    'its variables would merge into the existing host or group.' % (machine_id, hostname)
                )
            host = self.inventory.add_host(hostname)
            hostvars = convert_keys(machine, camel_to_snake)
            for key, value in hostvars.items():
                self.inventory.set_variable(host, key, value)
            address = select_machine_address(machine, address_family)
            if address:
                self.inventory.set_variable(host, 'ansible_host', address)
            for group in default_machine_group_names(machine):
                group = self._sanitize_group_name(group).lower()
                if group in self.inventory.hosts:
                    raise AnsibleParserError(
                        'Machine host name %r equals the derived group name %r; Ansible '
                        'cannot hold a host and a group with the same name.' % (hostname, group)
                    )
                self.inventory.add_group(group)
                self.inventory.add_child(group, host)
            self._set_composite_vars(compose, hostvars, host, strict=strict)
            self._add_host_to_composed_groups(composed_groups, hostvars, host, strict=strict)
            self._add_host_to_keyed_groups(keyed_groups, hostvars, host, strict=strict)
