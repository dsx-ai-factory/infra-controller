# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""Unit tests for the nvidia.infra_controller.nico inventory plugin.

The plugin is loaded through ansible's plugin loader against a real
collection tree (a symlink to ansible/), because option defaults and the
constructed/inventory_cache doc fragments only resolve for a loader-visible
collection plugin. The conftest sys.modules aliases for module_utils are
dropped first so the real collection packages resolve instead.
"""

import os
import sys
import tempfile

import pytest

# These tests exercise the plugin through ansible's plugin loader, which the
# conftest fallback (for environments without ansible-core) cannot provide.
# Skip before dropping the conftest's ansible_collections aliases, so the
# mock-based test modules keep them and the whole unit directory still
# collects and runs without ansible-core installed. The skip is raised
# outside the except block so it does not chain the ImportError: chained
# tracebacks make the formatter probe the conftest's mock ansible module,
# which has no __spec__ and crashes collection on Python 3.15.
try:
    from ansible.plugins.loader import init_plugin_loader, inventory_loader
    _HAVE_PLUGIN_LOADER = True
except ImportError:
    _HAVE_PLUGIN_LOADER = False

if not _HAVE_PLUGIN_LOADER:
    pytest.skip('ansible-core is required for the inventory plugin tests', allow_module_level=True)

from ansible.errors import AnsibleParserError  # noqa: E402

for _name in [n for n in list(sys.modules) if n.startswith('ansible_collections')]:
    del sys.modules[_name]

_COLLECTIONS_ROOT = tempfile.mkdtemp(prefix='nico-inventory-tests-')
_COLLECTION_DST = os.path.join(_COLLECTIONS_ROOT, 'ansible_collections', 'nvidia', 'infra_controller')
os.makedirs(os.path.dirname(_COLLECTION_DST))
os.symlink(os.path.abspath(os.path.join(os.path.dirname(__file__), '..', '..')), _COLLECTION_DST)
os.environ.setdefault('ANSIBLE_COLLECTIONS_PATH', _COLLECTIONS_ROOT)

# The prefix keeps this checkout's collection tree first even when
# ANSIBLE_COLLECTIONS_PATH is already set in the environment: without it the
# loader (and the imports below) would resolve an installed copy of the
# collection instead of the code under test.
init_plugin_loader(prefix_collections_path=[_COLLECTIONS_ROOT])

from ansible_collections.nvidia.infra_controller.plugins.inventory import nico  # noqa: E402
from ansible_collections.nvidia.infra_controller.plugins.inventory.nico import (  # noqa: E402
    build_instance_query,
    default_group_names,
    select_address,
    shape_hostvars,
)


def convert_keys_expected(instance):
    """snake_case keys of an instance, for the no-derived-variables test."""
    from ansible_collections.nvidia.infra_controller.plugins.module_utils.common import convert_keys, camel_to_snake

    return convert_keys(instance, camel_to_snake)


def _instance(**overrides):
    """A minimal Instance payload in the API's camelCase shape."""
    instance = {
        'id': 'inst-1',
        'name': 'gpu-node-1',
        'tenantId': 'tenant-a',
        'siteId': 'site-a',
        'instanceTypeId': 'type-dgx',
        'vpcId': 'vpc-a',
        'machineId': 'machine-1',
        'status': 'Ready',
        'labels': {'env': 'prod'},
        'interfaces': [
            {
                'device': 'data-0',
                'macAddress': '52:54:00:16:04:83',
                'isPhysical': True,
                'ipAddresses': ['192.0.2.10', 'fd00::10'],
                'subnetId': 'subnet-a',
            },
            {
                'device': 'data-1',
                'macAddress': '52:54:00:16:04:84',
                'isPhysical': False,
                'ipAddresses': ['198.51.100.20'],
                'subnetId': 'subnet-b',
            },
        ],
    }
    instance.update(overrides)
    return instance


def _machine(**overrides):
    """A minimal unattached Machine payload in the API's camelCase shape."""
    machine = {
        'id': 'machine-1',
        'hostname': 'bare-node-1',
        'serialNumber': 'SN-B300-42',
        'tenantId': 'tenant-a',
        'siteId': 'site-a',
        'status': 'Ready',
        'vendor': 'NVIDIA',
        'productName': 'DGX B300',
        'machineInterfaces': [
            {
                'hostname': 'bare-node-1',
                'macAddress': '52:54:00:16:04:85',
                'isPrimary': True,
                'ipAddresses': ['192.0.2.20'],
                'subnetId': 'subnet-c',
            },
        ],
    }
    machine.update(overrides)
    return machine


class TestCanonicalizeUuidFilters:
    def test_uuid_options_lowercased(self):
        filters = nico.canonicalize_uuid_filters({
            'site_ids': ['550E8400-E29B-41D4-A716-446655440000'],
            'vpc_ids': 'AABBCCDD-EEFF-0011-2233-445566778899',
            'statuses': ['Ready'],
            'query': 'DGX',
        })
        assert filters['site_ids'] == ['550e8400-e29b-41d4-a716-446655440000']
        assert filters['vpc_ids'] == ['aabbccdd-eeff-0011-2233-445566778899']
        # Non-UUID options keep their case.
        assert filters['statuses'] == ['Ready']
        assert filters['query'] == 'DGX'

    def test_malformed_values_pass_through(self):
        filters = nico.canonicalize_uuid_filters({'site_ids': ['not-a-uuid']})
        assert filters['site_ids'] == ['not-a-uuid']

    def test_missing_options_untouched(self):
        assert nico.canonicalize_uuid_filters({}) == {}


class TestBuildInstanceQuery:
    def test_empty_filters(self):
        assert build_instance_query({}) == {}

    def test_none_and_empty_values_dropped(self):
        assert build_instance_query({'site_ids': None, 'statuses': []}) == {}

    def test_list_values_passed_through(self):
        params = build_instance_query({'site_ids': ['site-a', 'site-b'], 'statuses': ['Ready']})
        assert params == {'siteId': ['site-a', 'site-b'], 'status': ['Ready']}

    def test_single_value_normalized_to_list(self):
        assert build_instance_query({'vpc_ids': 'vpc-a'}) == {'vpcId': ['vpc-a']}

    def test_query_string_included(self):
        assert build_instance_query({'query': 'dgx'}) == {'query': 'dgx'}

    def test_keys_are_camelcase_api_fields(self):
        # Required for NicoClient's client-side filtering behind the proxy.
        assert 'siteId' in build_instance_query({'site_ids': ['x']})
        assert 'networkSecurityGroupId' in build_instance_query({'network_security_group_ids': ['x']})


class TestShapeHostvars:
    def test_keys_converted_to_snake_case(self):
        hostvars = shape_hostvars(_instance())
        assert hostvars['site_id'] == 'site-a'
        assert hostvars['machine_id'] == 'machine-1'
        assert hostvars['instance_type_id'] == 'type-dgx'

    def test_labels_keys_preserved(self):
        hostvars = shape_hostvars(_instance())
        assert hostvars['labels'] == {'env': 'prod'}

    def test_interfaces_available(self):
        hostvars = shape_hostvars(_instance())
        assert hostvars['interfaces'][0]['mac_address'] == '52:54:00:16:04:83'
        assert hostvars['interfaces'][0]['is_physical'] is True

    def test_no_derived_variables(self):
        # The plugin exposes the API payload only; consumers define their own
        # mappings with compose rather than the plugin deriving them.
        hostvars = shape_hostvars(_instance())
        assert set(hostvars) == set(convert_keys_expected(_instance()))

    def test_machine_nested_when_present(self):
        machine = {'id': 'machine-1', 'productName': 'DGX B300', 'serialNumber': 'SN123'}
        hostvars = shape_hostvars(_instance(), machine)
        assert hostvars['machine']['product_name'] == 'DGX B300'
        assert hostvars['machine']['serial_number'] == 'SN123'

    def test_machine_absent_when_not_requested(self):
        assert 'machine' not in shape_hostvars(_instance())


class TestSelectAddress:
    def test_prefers_physical_interface_ipv4(self):
        assert select_address(_instance()) == '192.0.2.10'

    def test_ipv6_family_selected(self):
        assert select_address(_instance(), 'ipv6') == 'fd00::10'

    def test_no_addresses_returns_none(self):
        assert select_address(_instance(interfaces=[])) is None

    def test_missing_family_returns_none(self):
        instance = _instance(interfaces=[{'isPhysical': True, 'ipAddresses': ['fd00::10']}])
        assert select_address(instance, 'ipv4') is None

    def test_virtual_interface_used_when_physical_has_no_ip(self):
        instance = _instance(interfaces=[
            {'device': 'data-0', 'isPhysical': True, 'ipAddresses': []},
            {'device': 'data-1', 'isPhysical': False, 'ipAddresses': ['203.0.113.5']},
        ])
        assert select_address(instance) == '203.0.113.5'


class TestDefaultGroupNames:
    def test_all_groups(self):
        assert default_group_names(_instance()) == [
            'nico_site_site-a',
            'nico_tenant_tenant-a',
            'nico_instance_type_type-dgx',
            'nico_status_Ready',
        ]

    def test_null_fields_skipped(self):
        instance = _instance(instanceTypeId=None, status=None)
        assert default_group_names(instance) == ['nico_site_site-a', 'nico_tenant_tenant-a']


class _FakeClient(object):
    """Stands in for NicoClient: records calls, returns canned payloads."""

    instances = []
    machines = {}
    unattached_machines = []
    list_params = None
    machine_list_params = None
    machine_list_calls = None
    get_calls = None

    def __init__(self, module):
        self.params = module.params
        self.path_prefix = module.params.get('api_path_prefix') or 'nico'

    def list_all(self, path, params=None, require_complete=False):
        if path == nico.MACHINE_LIST_PATH:
            if _FakeClient.machine_list_calls is None:
                _FakeClient.machine_list_calls = []
            _FakeClient.machine_list_calls.append(params)
            _FakeClient.machine_list_params = params
            return list(_FakeClient.unattached_machines)
        _FakeClient.list_params = params
        return list(_FakeClient.instances)

    def get(self, path):
        if _FakeClient.get_calls is None:
            _FakeClient.get_calls = []
        _FakeClient.get_calls.append(path)
        for machine_id, machine in _FakeClient.machines.items():
            if path.endswith('/machine/%s' % machine_id):
                return machine
        return None


class TestMachineHelpers:
    def test_build_machine_query_pairs_site_with_has_instance(self):
        assert nico.build_machine_query('site-a') == {'siteId': 'site-a', 'hasInstance': 'false'}

    def test_is_unattached(self):
        assert nico.is_unattached({'id': 'm1'}) is True
        assert nico.is_unattached({'id': 'm1', 'instanceId': 'inst-1'}) is False
        assert nico.is_unattached({'id': 'm1', 'instanceId': None}) is True

    def test_matches_query_substring_across_fields(self):
        instance = _instance(description='GPU compute node', labels={'env': 'prod'})
        assert nico.matches_query(instance, 'gpu')
        assert nico.matches_query(instance, 'COMPUTE')
        assert nico.matches_query(instance, 'ready')
        assert nico.matches_query(instance, 'prod')
        assert not nico.matches_query(instance, 'b300')

    def test_matches_query_trims_and_matches_terms_as_alternatives(self):
        # The server trims the query and full-text-matches the
        # whitespace-separated terms as alternatives, in addition to the
        # whole-string substring match.
        instance = _instance(name='gpu', description='a node')
        assert nico.matches_query(instance, '  gpu  ')
        assert nico.matches_query(instance, 'gpu compute')
        # Terms are searched across name, status, and labels only: 'node'
        # lives in the description, which the whole-string branch alone
        # searches.
        assert not nico.matches_query(instance, 'compute node')
        assert not nico.matches_query(instance, 'dgx b300')

    def test_matches_query_whole_string_searches_description(self):
        instance = _instance(name='gpu', description='GPU compute node')
        assert nico.matches_query(instance, 'gpu compute')
        assert nico.matches_query(instance, 'compute node')

    def test_matches_query_operators_fall_back_to_whole_string(self):
        # Operator syntax is not supported in proxy mode: a query carrying
        # |, &, or ! only matches as the trimmed whole string, exactly like
        # the server's ILIKE branch — not term by term.
        instance = _instance(name='gpu')
        assert not nico.matches_query(instance, 'gpu | compute')
        literal = _instance(name='gpu', description='gpu | compute node')
        assert nico.matches_query(literal, 'gpu | compute')

    def test_matches_query_missing_fields(self):
        assert nico.matches_query({}, 'anything') is False

    def test_matches_vpc_ids_primary_and_interface(self):
        attached = _instance()
        attached['interfaces'][0]['vpcId'] = 'vpc-b'
        primary_only = _instance(id='inst-2', name='other')
        assert nico.matches_vpc_ids(_instance(), ['vpc-a']) is True
        assert nico.matches_vpc_ids(attached, ['vpc-b']) is True
        assert nico.matches_vpc_ids(attached, ['vpc-c']) is False
        assert nico.matches_vpc_ids(_instance(interfaces=[]), ['vpc-a']) is True
        assert nico.matches_vpc_ids(primary_only, ['vpc-z']) is False

    def test_matches_vpc_ids_secondary(self):
        # The API fills secondaryVpcIds with interface VPCs and the VPCs
        # behind interface VPC prefixes, both excluding the primary.
        prefixed = _instance(secondaryVpcIds=['vpc-b'])
        assert nico.matches_vpc_ids(prefixed, ['vpc-b']) is True
        assert nico.matches_vpc_ids(prefixed, ['vpc-a']) is True
        assert nico.matches_vpc_ids(prefixed, ['vpc-c']) is False


class _FakeCache(object):
    """Minimal stand-in for the CachePluginAdjudicator."""

    def __init__(self):
        self.store = {}
        self.writes = 0

    def get(self, key, default=None):
        return self.store.get(key, default)

    def __getitem__(self, key):
        return self.store[key]

    def __setitem__(self, key, value):
        self.store[key] = value

    def update_cache_if_changed(self):
        self.writes += 1


class TestCache:
    @pytest.fixture
    def cached_parse(self, tmp_path, monkeypatch):
        fake_cache = _FakeCache()

        def _load_cache_plugin(self):
            self._cache = fake_cache

        monkeypatch.setattr(nico.InventoryModule, 'load_cache_plugin', _load_cache_plugin)
        monkeypatch.setattr(nico, 'NicoClient', _FakeClient)

        def _parse(instances, cache=True, unattached_machines=None, extra_config=''):
            _FakeClient.instances = instances
            _FakeClient.machines = {}
            _FakeClient.unattached_machines = unattached_machines or []
            _FakeClient.machine_list_calls = None
            source = TestParse._write_source(tmp_path, 'cache: true\n' + extra_config)
            from ansible.inventory.data import InventoryData
            from ansible.parsing.dataloader import DataLoader

            inventory = InventoryData()
            plugin = inventory_loader.get('nvidia.infra_controller.nico')
            plugin.parse(inventory, DataLoader(), source, cache=cache)
            return inventory

        return _parse, fake_cache

    def test_valid_cache_entry_reused(self, cached_parse):
        parse, fake_cache = cached_parse
        first = parse(
            [_instance()],
            unattached_machines=[_machine()],
            extra_config='include_machines: true\n',
        )
        assert fake_cache.writes == 1
        assert 'bare-node-1' in [h.name for h in first.hosts.values()]
        second = parse([_instance()], extra_config='include_machines: true\n')
        # No refetch: the entry matches the current fetch options, and the
        # machine host survives from the cache despite the emptied source.
        assert fake_cache.writes == 1
        assert _FakeClient.machine_list_calls is None
        assert 'bare-node-1' in [h.name for h in second.hosts.values()]

    def test_stale_options_force_refetch(self, cached_parse):
        parse, fake_cache = cached_parse
        parse([_instance()])
        # A cache entry written without machine fetching must not serve as
        # a valid (empty) machine result once the option is enabled.
        inventory = parse(
            [_instance()],
            unattached_machines=[_machine()],
            extra_config='include_machines: true\n',
        )
        assert fake_cache.writes == 2
        assert _FakeClient.machine_list_calls == [None]
        assert 'bare-node-1' in [h.name for h in inventory.hosts.values()]

    def test_refresh_skips_read_but_writes(self, cached_parse):
        parse, fake_cache = cached_parse
        parse([_instance(name='old-node')])
        # cache=False is the refresh signal: read is skipped, but the fresh
        # data replaces the persistent entry.
        inventory = parse([_instance(name='new-node')], cache=False)
        assert fake_cache.writes == 2
        assert inventory.get_host('new-node') is not None
        cached_entry = fake_cache.store[list(fake_cache.store)[0]]
        assert any(i.get('name') == 'new-node' for i in cached_entry['instances'])

    def test_changed_filters_force_refetch(self, cached_parse):
        parse, fake_cache = cached_parse
        parse([_instance()], extra_config='site_ids:\n  - site-a\n')
        # The entry was written for a different request scope; it must not
        # serve site A's records for a site B request.
        inventory = parse([_instance(name='site-b-node')], extra_config='site_ids:\n  - site-b\n')
        assert fake_cache.writes == 2
        assert inventory.get_host('site-b-node') is not None

    def test_include_instances_change_forces_refetch(self, cached_parse):
        parse, fake_cache = cached_parse
        parse([_instance()])
        # A machine-only request cannot reuse the instance-bearing entry.
        parse([_instance()], extra_config='include_instances: false\n')
        assert fake_cache.writes == 2


class TestParse:
    @staticmethod
    def _write_source(tmp_path, extra_config=''):
        path = tmp_path / 'nico.yml'
        path.write_text(
            'plugin: nvidia.infra_controller.nico\n'
            'api_url: https://api.nico.example\n'
            'api_token: token\n'
            'org: my-org\n' + extra_config
        )
        return str(path)

    @pytest.fixture
    def parsed(self, tmp_path, monkeypatch):
        def _parse(instances, machines=None, unattached_machines=None, extra_config=''):
            _FakeClient.instances = instances
            _FakeClient.machines = machines or {}
            _FakeClient.unattached_machines = unattached_machines or []
            _FakeClient.list_params = None
            _FakeClient.machine_list_params = None
            _FakeClient.machine_list_calls = None
            _FakeClient.get_calls = None
            monkeypatch.setattr(nico, 'NicoClient', _FakeClient)

            from ansible.inventory.data import InventoryData
            from ansible.parsing.dataloader import DataLoader

            source = self._write_source(tmp_path, extra_config)
            inventory = InventoryData()
            plugin = inventory_loader.get('nvidia.infra_controller.nico')
            assert plugin is not None
            plugin.parse(inventory, DataLoader(), source)
            return inventory

        return _parse

    def test_hosts_and_hostvars(self, parsed):
        inventory = parsed([_instance()])
        host = inventory.get_host('gpu-node-1')
        assert host is not None
        assert host.vars['site_id'] == 'site-a'
        assert host.vars['interfaces'][0]['mac_address'] == '52:54:00:16:04:83'
        assert host.vars['ansible_host'] == '192.0.2.10'

    def test_compose_builds_interface_id_to_mac_mapping(self, parsed):
        # Downstream consumers own their mappings; the plugin only exposes
        # interfaces. Interfaces can share a device name and can carry a
        # null mac_address, so the map is keyed by interface ID and the
        # nulls are dropped. Compose values are bare Jinja expressions:
        # ansible-core 2.19+ rejects {{ }} delimiters here.
        instance = _instance(
            interfaces=[
                {'id': 'ifc-1', 'device': 'data-0', 'macAddress': '52:54:00:16:04:83', 'isPhysical': True, 'ipAddresses': ['192.0.2.10']},
                {'id': 'ifc-2', 'device': 'data-0', 'macAddress': '52:54:00:16:04:84', 'isPhysical': False, 'ipAddresses': []},
                {'id': 'ifc-3', 'device': 'data-1', 'macAddress': None, 'isPhysical': False, 'ipAddresses': []},
            ],
        )
        inventory = parsed(
            [instance],
            extra_config=(
                'compose:\n'
                "  interface_macs: interfaces | selectattr('mac_address')"
                " | items2dict(key_name='id', value_name='mac_address')\n"
            ),
        )
        host = inventory.get_host('gpu-node-1')
        assert host.vars['interface_macs'] == {
            'ifc-1': '52:54:00:16:04:83',
            'ifc-2': '52:54:00:16:04:84',
        }

    def test_host_name_falls_back_to_id(self, parsed):
        inventory = parsed([_instance(name=None)])
        assert inventory.get_host('inst-1') is not None

    def test_host_name_option_uses_id(self, parsed):
        inventory = parsed([_instance()], extra_config='host_name: id\n')
        assert inventory.get_host('inst-1') is not None

    def test_default_groups_created(self, parsed):
        inventory = parsed([_instance()])
        assert 'nico_site_site_a' in inventory.groups
        assert 'nico_tenant_tenant_a' in inventory.groups
        assert 'gpu-node-1' in [h.name for h in inventory.groups['nico_status_ready'].hosts]

    def test_status_filter_default_is_ready(self, parsed):
        # The documented default (['Ready']) must reach the API as a filter.
        parsed([_instance()])
        assert _FakeClient.list_params.get('status') == ['Ready']

    def test_empty_statuses_disables_filter(self, parsed):
        parsed([_instance()], extra_config='statuses: []\n')
        assert 'status' not in (_FakeClient.list_params or {})

    def test_site_filter_forwarded(self, parsed):
        parsed([_instance()], extra_config='site_ids:\n  - site-a\n')
        assert _FakeClient.list_params.get('siteId') == ['site-a']

    def test_uppercase_uuid_filter_canonicalized(self, parsed):
        # The proxy compares filter values as exact strings against the
        # lowercase UUIDs in responses; an uppercase spelling must not
        # silently drop every match.
        parsed(
            [_instance()],
            extra_config='operating_system_ids:\n  - 550E8400-E29B-41D4-A716-446655440000\n',
        )
        assert _FakeClient.list_params.get('operatingSystemId') == ['550e8400-e29b-41d4-a716-446655440000']

    def test_ansible_host_unset_without_addresses(self, parsed):
        inventory = parsed([_instance(interfaces=[])])
        assert 'ansible_host' not in inventory.get_host('gpu-node-1').vars

    def test_compose_overrides_ansible_host(self, parsed):
        inventory = parsed(
            [_instance()],
            extra_config='compose:\n  ansible_host: interfaces[1].ip_addresses[0]\n',
        )
        assert inventory.get_host('gpu-node-1').vars['ansible_host'] == '198.51.100.20'

    def test_keyed_groups(self, parsed):
        inventory = parsed(
            [_instance()],
            extra_config='keyed_groups:\n  - key: site_id\n    prefix: nico_zone\n',
        )
        assert 'gpu-node-1' in [h.name for h in inventory.groups['nico_zone_site_a'].hosts]

    def test_composed_groups(self, parsed):
        inventory = parsed(
            [_instance()],
            extra_config='groups:\n  assigned_hosts: machine_id is not none\n',
        )
        assert 'gpu-node-1' in [h.name for h in inventory.groups['assigned_hosts'].hosts]

    def test_machine_fetched_when_included(self, parsed):
        machine = {'id': 'machine-1', 'productName': 'DGX B300'}
        inventory = parsed(
            [_instance()],
            machines={'machine-1': machine},
            extra_config='include_machine_facts: true\n',
        )
        host = inventory.get_host('gpu-node-1')
        assert host.vars['machine']['product_name'] == 'DGX B300'

    def test_machine_not_fetched_by_default(self, parsed):
        inventory = parsed([_instance()], machines={'machine-1': {'id': 'machine-1'}})
        assert 'machine' not in inventory.get_host('gpu-node-1').vars

    def test_machines_not_listed_by_default(self, parsed):
        inventory = parsed([_instance()], unattached_machines=[_machine()])
        assert _FakeClient.machine_list_params is None
        assert len(inventory.hosts) == 1

    def test_machine_hosts_when_included(self, parsed):
        inventory = parsed(
            [],
            unattached_machines=[_machine()],
            extra_config='include_machines: true\n',
        )
        host = inventory.get_host('bare-node-1')
        assert host is not None
        assert host.vars['serial_number'] == 'SN-B300-42'
        assert host.vars['machine_interfaces'][0]['mac_address'] == '52:54:00:16:04:85'
        assert host.vars['ansible_host'] == '192.0.2.20'

    def test_machine_list_query_scopes_unattached_and_sites(self, parsed):
        # hasInstance only travels with a siteId (the API rejects it
        # otherwise), and the machine handler reads a single siteId. The
        # hasInstance=false filter applies at query time; a Machine
        # assigned before the response is built comes back with a
        # populated instanceId and must not become a host.
        assigned = _machine(id='machine-9', hostname='assigned-node', instanceId='inst-9')
        inventory = parsed(
            [],
            unattached_machines=[_machine(), assigned],
            extra_config='include_machines: true\nsite_ids:\n  - site-a\n',
        )
        assert _FakeClient.machine_list_calls == [{'siteId': 'site-a', 'hasInstance': 'false'}]
        assert inventory.get_host('bare-node-1') is not None
        assert inventory.get_host('assigned-node') is None

    def test_machine_list_one_request_per_site(self, parsed):
        parsed(
            [],
            unattached_machines=[_machine()],
            extra_config='include_machines: true\nsite_ids:\n  - site-a\n  - site-b\n',
        )
        assert _FakeClient.machine_list_calls == [
            {'siteId': 'site-a', 'hasInstance': 'false'},
            {'siteId': 'site-b', 'hasInstance': 'false'},
        ]

    def test_machine_list_deduplicates_repeated_sites(self, parsed):
        parsed(
            [],
            unattached_machines=[_machine()],
            extra_config='include_machines: true\nsite_ids:\n  - site-a\n  - site-a\n',
        )
        assert _FakeClient.machine_list_calls == [{'siteId': 'site-a', 'hasInstance': 'false'}]

    def test_machine_list_unscoped_filters_instance_id_client_side(self, parsed):
        # Without site_ids, hasInstance cannot be sent (the API rejects it
        # without siteId): fetch broadly, keep machines with no instanceId.
        attached = _machine(id='machine-2', hostname='attached-node', instanceId='inst-9')
        inventory = parsed(
            [],
            unattached_machines=[_machine(), attached],
            extra_config='include_machines: true\n',
        )
        assert _FakeClient.machine_list_calls == [None]
        assert inventory.get_host('bare-node-1') is not None
        assert inventory.get_host('attached-node') is None

    def test_machine_list_proxy_never_sends_has_instance(self, parsed):
        # Behind the site proxy, list parameters become client-side
        # response-field equality filters; hasInstance is not a response
        # field, so it must not be sent and attachment is filtered on
        # instanceId instead. siteId is a response field and is forwarded.
        attached = _machine(id='machine-2', hostname='attached-node', instanceId='inst-9')
        inventory = parsed(
            [],
            unattached_machines=[_machine(), attached],
            extra_config=(
                'include_machines: true\n'
                'api_path_prefix: site-proxy\n'
                'site_ids:\n  - site-a\n'
            ),
        )
        assert _FakeClient.machine_list_calls == [{'siteId': ['site-a']}]
        assert inventory.get_host('bare-node-1') is not None
        assert inventory.get_host('attached-node') is None

    def test_query_not_forwarded_in_proxy_mode(self, parsed):
        # The proxy filters list parameters as response-field equality:
        # 'query' is not a response field, so it is applied client-side
        # with the API's substring semantics instead.
        other = _instance(id='inst-2', name='compute-node', status='Ready')
        inventory = parsed(
            [_instance(), other],
            extra_config='api_path_prefix: site-proxy\nquery: gpu\n',
        )
        assert 'query' not in (_FakeClient.list_params or {})
        assert inventory.get_host('gpu-node-1') is not None
        assert inventory.get_host('compute-node') is None

    def test_query_forwarded_in_direct_mode(self, parsed):
        parsed([_instance()], extra_config='query: gpu\n')
        assert _FakeClient.list_params.get('query') == 'gpu'

    def test_vpc_membership_filtered_client_side_in_proxy_mode(self, parsed):
        # The API's VPC predicate covers interface VPCs, not just the
        # primary; the proxy's equality filter cannot express that.
        attached = _instance(id='inst-2', name='iface-vpc-node')
        attached['interfaces'][0]['vpcId'] = 'vpc-b'
        inventory = parsed(
            [_instance(), attached],
            extra_config='api_path_prefix: site-proxy\nvpc_ids:\n  - vpc-b\n',
        )
        assert 'vpcId' not in (_FakeClient.list_params or {})
        # The primary-vpc-a instance is excluded; the instance whose
        # interface is in vpc-b survives.
        assert [h.name for h in inventory.hosts.values()] == ['iface-vpc-node']

    def test_vpc_ids_forwarded_in_direct_mode(self, parsed):
        parsed([_instance()], extra_config='vpc_ids:\n  - vpc-a\n')
        assert _FakeClient.list_params.get('vpcId') == ['vpc-a']

    def test_duplicate_instance_names_rejected(self, parsed):
        # Instance names are unique per tenant and Site, not globally.
        with pytest.raises(AnsibleParserError, match='host_name: id'):
            parsed(
                [_instance(), _instance(id='inst-2')],
            )

    @staticmethod
    def _parse_into(inventory, tmp_path, name, extra_config):
        source = tmp_path / name
        source.write_text(
            'plugin: nvidia.infra_controller.nico\n'
            'api_url: https://api.nico.example\n'
            'api_token: token\n'
            'org: my-org\n' + extra_config
        )
        from ansible.parsing.dataloader import DataLoader

        plugin = inventory_loader.get('nvidia.infra_controller.nico')
        plugin.parse(inventory, DataLoader(), str(source))

    def test_same_name_across_sources_rejected(self, tmp_path, monkeypatch):
        # seen-hostname state does not carry across sources, so the check
        # must consult the inventory: a west 'worker' must not silently
        # overwrite the east 'worker' host a previous source created.
        monkeypatch.setattr(nico, 'NicoClient', _FakeClient)
        from ansible.inventory.data import InventoryData

        inventory = InventoryData()
        _FakeClient.instances = [_instance(name='worker')]
        self._parse_into(inventory, tmp_path, 'east.yml', 'site_ids:\n  - site-a\n')
        _FakeClient.instances = [_instance(id='inst-2', name='worker')]
        with pytest.raises(AnsibleParserError, match='host_name: id'):
            self._parse_into(inventory, tmp_path, 'west.yml', 'site_ids:\n  - site-b\n')

    def test_same_instance_across_sources_merges(self, tmp_path, monkeypatch):
        # Overlapping sources that both select the same instance keep
        # merging into one host.
        monkeypatch.setattr(nico, 'NicoClient', _FakeClient)
        from ansible.inventory.data import InventoryData

        inventory = InventoryData()
        _FakeClient.instances = [_instance()]
        self._parse_into(inventory, tmp_path, 'one.yml', 'statuses:\n  - Ready\n')
        _FakeClient.instances = [_instance()]
        self._parse_into(inventory, tmp_path, 'two.yml', 'site_ids:\n  - site-a\n')
        assert list(inventory.hosts) == ['gpu-node-1']

    def test_same_machine_across_sources_merges(self, tmp_path, monkeypatch):
        # Overlapping sources that both select the same unattached Machine
        # must not produce a second host under the machine ID: hardware
        # plays would run twice against one physical machine.
        monkeypatch.setattr(nico, 'NicoClient', _FakeClient)
        from ansible.inventory.data import InventoryData

        inventory = InventoryData()
        _FakeClient.instances = []
        _FakeClient.unattached_machines = [_machine()]
        self._parse_into(
            inventory, tmp_path, 'one.yml', 'include_machines: true\ninclude_instances: false\nsite_ids:\n  - site-a\n',
        )
        self._parse_into(
            inventory, tmp_path, 'two.yml', 'include_machines: true\ninclude_instances: false\n',
        )
        assert list(inventory.hosts) == ['bare-node-1']

    def test_instance_named_like_group_rejected(self, parsed):
        # set_variable resolves groups before hosts: a host named "all"
        # would write its variables onto the all group.
        with pytest.raises(AnsibleParserError, match='host_name: id'):
            parsed([_instance(name='all')])

    def test_instance_named_like_later_group_rejected(self, parsed):
        # The host is added first, so the earlier group check cannot catch
        # its own status group: add_child would resolve both names to the
        # group and fail with a bare "can't add group to itself".
        with pytest.raises(AnsibleParserError, match='host_name: id'):
            parsed([_instance(name='nico_status_ready')])

    def test_machine_named_like_later_group_rejected(self, parsed):
        with pytest.raises(AnsibleParserError, match='same name'):
            parsed(
                [],
                unattached_machines=[_machine(hostname='nico_machine_status_ready')],
                extra_config='include_machines: true\n',
            )

    def test_machine_named_like_group_falls_back_to_id(self, parsed):
        inventory = parsed(
            [],
            unattached_machines=[_machine(hostname='all')],
            extra_config='include_machines: true\n',
        )
        assert inventory.get_host('machine-1') is not None
        assert 'all' not in inventory.hosts or inventory.get_host('machine-1')

    def test_machine_id_collision_rejected(self, parsed):
        # The instance is named after the machine's UUID, so even the ID
        # fallback is taken: merging would overwrite the instance host.
        machine = _machine(hostname=None, serialNumber=None, id='gpu-node-1')
        with pytest.raises(AnsibleParserError, match='already taken'):
            parsed([_instance()], unattached_machines=[machine], extra_config='include_machines: true\n')

    def test_machine_host_name_falls_back_to_serial_then_id(self, parsed):
        inventory = parsed(
            [],
            unattached_machines=[_machine(hostname=None), _machine(hostname=None, serialNumber=None)],
            extra_config='include_machines: true\n',
        )
        assert inventory.get_host('SN-B300-42') is not None
        assert inventory.get_host('machine-1') is not None

    def test_machine_host_name_collision_falls_back_to_id(self, parsed):
        inventory = parsed(
            [_instance(name='bare-node-1')],
            unattached_machines=[_machine()],
            extra_config='include_machines: true\n',
        )
        # The instance keeps the name; the machine is still addressable by ID
        # instead of the two hosts merging.
        assert inventory.get_host('bare-node-1').vars['id'] == 'inst-1'
        assert inventory.get_host('machine-1') is not None

    def test_machine_address_prefers_primary_interface(self, parsed):
        machine = _machine(
            machineInterfaces=[
                {'isPrimary': False, 'ipAddresses': ['198.51.100.20']},
                {'isPrimary': True, 'ipAddresses': ['192.0.2.20']},
            ],
        )
        inventory = parsed([], unattached_machines=[machine], extra_config='include_machines: true\n')
        assert inventory.get_host('bare-node-1').vars['ansible_host'] == '192.0.2.20'

    def test_machine_default_groups(self, parsed):
        inventory = parsed(
            [],
            unattached_machines=[_machine()],
            extra_config='include_machines: true\n',
        )
        assert 'bare-node-1' in [h.name for h in inventory.groups['nico_site_site_a'].hosts]
        assert 'bare-node-1' in [h.name for h in inventory.groups['nico_machine_status_ready'].hosts]
        # Machine statuses group separately from instance statuses, and
        # unattached Machines carry no Tenant, so there is no Tenant group.
        assert 'nico_status_ready' not in inventory.groups
        assert 'nico_tenant_tenant_a' not in inventory.groups

    def test_machine_constructed_options_apply(self, parsed):
        inventory = parsed(
            [],
            unattached_machines=[_machine()],
            extra_config=(
                'include_machines: true\n'
                'compose:\n  ansible_host: machine_interfaces[0].ip_addresses[0]\n'
            ),
        )
        assert inventory.get_host('bare-node-1').vars['ansible_host'] == '192.0.2.20'

    def test_verify_file_accepts_yaml_by_extension(self, tmp_path):
        # Like ansible.builtin.auto and constructed: the plugin key is
        # validated by the auto plugin's DataLoader and by
        # _read_config_data, not here — re-parsing with yaml.safe_load
        # would reject Vault-encrypted sources the DataLoader handles.
        plugin = inventory_loader.get('nvidia.infra_controller.nico')
        (tmp_path / 'any.yml').touch()
        (tmp_path / 'any.yaml').touch()
        (tmp_path / 'any.txt').touch()
        assert plugin.verify_file(str(tmp_path / 'any.yml')) is True
        assert plugin.verify_file(str(tmp_path / 'any.yaml')) is True
        assert plugin.verify_file(str(tmp_path / 'any.txt')) is False

    def test_include_instances_false_skips_instance_fetch(self, parsed):
        # Provider-only orgs have no Tenant Admin role, so the instance
        # list would fail with 403; a machine-only inventory skips it.
        inventory = parsed(
            [_instance()],
            unattached_machines=[_machine()],
            extra_config='include_machines: true\ninclude_instances: false\n',
        )
        assert _FakeClient.list_params is None
        assert inventory.get_host('gpu-node-1') is None
        assert inventory.get_host('bare-node-1') is not None

    def test_include_instances_false_skips_machine_facts(self, parsed):
        # include_machine_facts fetches per-instance data, so it cannot run
        # without instances.
        parsed(
            [],
            machines={'machine-1': {'id': 'machine-1'}},
            unattached_machines=[_machine()],
            extra_config=(
                'include_machines: true\n'
                'include_instances: false\n'
                'include_machine_facts: true\n'
            ),
        )
        assert _FakeClient.get_calls is None
