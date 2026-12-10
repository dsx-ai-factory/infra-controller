# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
"""Unit tests for the Galaxy release-history collector.

The network calls are stubbed: these tests pin the version filtering, the
earliest-version mapping, and the fail-closed error handling.
"""
import os
import sys
import unittest

_TOOLS_GENERATE = os.path.join(
    os.path.dirname(__file__), '..', '..', '..', '..', 'contrib', 'tools', 'generate',
)
sys.path.insert(0, _TOOLS_GENERATE)

import release_history  # noqa: E402


class GalaxyStubTestCase(unittest.TestCase):
    """Base class restoring the real Galaxy queries after each test.

    The standard unittest loader selects classes by name, so test classes
    in this module run in an order no one should have to reason about;
    unscoped assignments to the module functions would leak between them.
    """

    def setUp(self):
        super().setUp()
        self._real_list_versions = release_history.list_versions
        self._real_version_modules = release_history.version_modules
        self._real_fetch_json = release_history.fetch_json

    def tearDown(self):
        release_history.list_versions = self._real_list_versions
        release_history.version_modules = self._real_version_modules
        release_history.fetch_json = self._real_fetch_json
        super().tearDown()

    def stub_publication_record(self, entries, modules_by_version):
        """Stub the Galaxy queries with a fixed publication record.

        ``entries`` is a list of ``{'version', 'created_at'}`` dicts, in
        the newest-first order the Galaxy versions API returns.
        """

        release_history.list_versions = lambda collection: [dict(e) for e in entries]
        release_history.version_modules = (
            lambda collection, version: modules_by_version.get(version, [])
        )


class SemverKeyTests(unittest.TestCase):
    def test_orders_versions_numerically(self):
        ordered = ['1.2.0', '1.10.0', '2.0.0']
        self.assertEqual(
            sorted(reversed(ordered), key=release_history.semver_key), ordered
        )

    def test_rejects_non_strict_versions(self):
        for bad in ('1.2', 'v1.2.0', '1.2.3-rc.1', '1.2.3+build'):
            with self.subTest(bad):
                with self.assertRaises(ValueError):
                    release_history.semver_key(bad)


class ListVersionsTests(GalaxyStubTestCase):
    def test_follows_root_relative_pagination_links(self):
        pages = {
            'https://galaxy.ansible.com/api/v3/plugin/ansible/content/'
            'published/collections/index/n/x/versions/?limit=100': {
                'data': [{'version': '2.2.0', 'created_at': '2026-02-01T00:00:00Z'}],
                'links': {'next': '/api/v3/plugin/ansible/content/published/'
                                  'collections/index/n/x/versions/'
                                  '?limit=100&offset=100'},
            },
            'https://galaxy.ansible.com/api/v3/plugin/ansible/content/'
            'published/collections/index/n/x/versions/'
            '?limit=100&offset=100': {
                'data': [{'version': '2.1.0', 'created_at': '2026-01-01T00:00:00Z'}],
                'links': {'next': None},
            },
        }
        release_history.fetch_json = lambda url: pages[url]
        self.assertEqual(
            [e['version'] for e in release_history.list_versions('n/x')],
            ['2.2.0', '2.1.0'],
        )

    def test_rejects_a_malformed_versions_page(self):
        # HTTP 200 with a body missing the required fields must not be
        # accepted as an empty publication record.
        for body in (
            {},
            {'data': []},
            {'links': {}},
            # The last page must be terminated by an explicit null next
            # link; a missing or non-string value could silently drop
            # older pages.
            {'data': [], 'links': {'next': False}},
            {'data': [], 'links': {'next': ''}},
            # A missing next key is not the same as an explicit null.
            {'data': [], 'links': {}},
        ):
            with self.subTest(body=body):
                release_history.fetch_json = lambda url, b=body: dict(b)
                with self.assertRaises(SystemExit):
                    release_history.list_versions('n/x')

    def test_rejects_pagination_links_away_from_galaxy(self):
        release_history.fetch_json = lambda url: {
            'data': [{'version': '2.1.0', 'created_at': '2026-01-01T00:00:00Z'}],
            'links': {'next': 'https://example.invalid/next'},
        }
        with self.assertRaises(SystemExit):
            release_history.list_versions('n/x')


class VersionModulesTests(GalaxyStubTestCase):
    def test_rejects_a_detail_without_contents(self):
        release_history.fetch_json = lambda url: {}
        with self.assertRaises(SystemExit):
            release_history.version_modules('n/x', '2.6.0')

    def test_returns_sorted_module_names(self):
        release_history.fetch_json = lambda url: {
            'metadata': {'contents': [
                {'name': 'b_module', 'content_type': 'module'},
                {'name': 'a_module', 'content_type': 'module'},
                {'name': 'a_plugin', 'content_type': 'filter'},
            ]},
        }
        self.assertEqual(
            release_history.version_modules('n/x', '2.6.0'),
            ['a_module', 'b_module'],
        )

    def test_rejects_entries_without_content_type(self):
        # A dropped entry would wrongly stamp a released module with the
        # current version, so a missing content_type must fail closed.
        release_history.fetch_json = lambda url: {
            'metadata': {'contents': [{'name': 'old_module'}]},
        }
        with self.assertRaises(SystemExit):
            release_history.version_modules('n/x', '2.6.0')


class BuildHistoryTests(GalaxyStubTestCase):
    def test_maps_each_module_to_its_earliest_version(self):
        self.stub_publication_record(
            entries=[
                {'version': '2.7.0', 'created_at': '2026-03-01T00:00:00Z'},
                {'version': '2.6.1', 'created_at': '2026-02-15T00:00:00Z'},
                {'version': '2.6.0', 'created_at': '2026-02-01T00:00:00Z'},
                {'version': '1.9.0', 'created_at': '2025-11-01T00:00:00Z'},
            ],
            modules_by_version={
                '2.6.0': ['b_module', 'a_module'],
                '2.6.1': ['a_module', 'c_module'],
                '2.7.0': ['a_module'],
            },
        )
        # 2.7.0 is not yet published: every earlier version is eligible.
        self.assertEqual(
            release_history.build_history('n/x', '2.7.0'),
            {'a_module': '2.6.0', 'b_module': '2.6.0', 'c_module': '2.6.1'},
        )

    def test_excludes_the_built_version_and_newer(self):
        self.stub_publication_record(
            entries=[
                {'version': '2.8.0', 'created_at': '2026-04-01T00:00:00Z'},
                {'version': '2.7.0', 'created_at': '2026-03-01T00:00:00Z'},
                {'version': '2.6.0', 'created_at': '2026-02-01T00:00:00Z'},
            ],
            modules_by_version={
                '2.6.0': ['old_module'],
                '2.7.0': ['shipped_in_2_7'],
                '2.8.0': ['shipped_in_2_8'],
            },
        )
        # A first build of 2.7.0 must not feed 2.7.0 (or anything newer)
        # back in as history.
        self.assertEqual(
            release_history.build_history('n/x', '2.7.0'),
            {'old_module': '2.6.0'},
        )

    def test_repair_rerun_ignores_later_publications(self):
        # 2.7.0 is already published; a 2.6.5 backport published afterwards
        # also ships backported_module. The repair rerun of 2.7.0 must
        # reproduce its original build, not retroactively adopt the
        # backport's module list.
        self.stub_publication_record(
            entries=[
                {'version': '2.6.5', 'created_at': '2026-03-15T00:00:00Z'},
                {'version': '2.7.0', 'created_at': '2026-03-01T00:00:00Z'},
                {'version': '2.6.0', 'created_at': '2026-02-01T00:00:00Z'},
            ],
            modules_by_version={
                '2.6.0': ['old_module'],
                '2.6.5': ['backported_module'],
            },
        )
        self.assertEqual(
            release_history.build_history('n/x', '2.7.0'),
            {'old_module': '2.6.0'},
        )

    def test_repair_rerun_orders_mixed_fraction_timestamps(self):
        # The repaired version has no fraction (zero microseconds); the
        # backport published 100ms later does. String comparison would
        # order 'Z' after '.', wrongly keeping the backport in history.
        self.stub_publication_record(
            entries=[
                {'version': '2.6.5', 'created_at': '2026-03-01T00:00:00.100000Z'},
                {'version': '2.7.0', 'created_at': '2026-03-01T00:00:00Z'},
                {'version': '2.6.0', 'created_at': '2026-02-01T00:00:00Z'},
            ],
            modules_by_version={
                '2.6.0': ['old_module'],
                '2.6.5': ['backported_module'],
            },
        )
        self.assertEqual(
            release_history.build_history('n/x', '2.7.0'),
            {'old_module': '2.6.0'},
        )

    def test_unknown_collection_has_no_history(self):
        self.stub_publication_record(entries=[], modules_by_version={})
        self.assertEqual(release_history.build_history('n/x', '2.6.0'), {})


if __name__ == '__main__':
    unittest.main()
