#!/usr/bin/env python3
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
"""Collect the released module history of the collection from Ansible Galaxy.

Galaxy is the publication record: NICo cuts final release tags on
``release/vX.Y`` branches that are never merged back into ``main``, so git
history and GitHub releases cannot identify which modules an earlier
release shipped. This script queries the Galaxy versions API and emits a
JSON map of module name -> the earliest published version that shipped it.

The release workflow passes the map to ``generate.py --released-modules``:
modules already in the map keep their original ``version_added``, and only
genuinely new modules are stamped with the version being built.

Fail-closed by design: any HTTP or JSON error stops the release rather
than silently treating published modules as new (Galaxy cannot republish
a version, so wrong ``version_added`` values would be permanent). An
unknown collection is reported by the versions list as an empty result,
so the first collection release simply has no history.
"""

import argparse
import json
import re
import sys
import urllib.error
import urllib.parse
import urllib.request

GALAXY_BASE = ('https://galaxy.ansible.com/api/v3/plugin/ansible/content/'
               'published/collections/index')
STRICT_SEMVER = re.compile(r'^(\d+)\.(\d+)\.(\d+)$')


def semver_key(version):
    """Return a sortable key for a strict X.Y.Z version string."""

    match = STRICT_SEMVER.match(version)
    if not match:
        raise ValueError('version %r is not strict X.Y.Z semver' % (version,))
    return tuple(int(part) for part in match.groups())


def fetch_json(url):
    """Fetch a URL as JSON, failing closed on any HTTP or parse error."""

    try:
        with urllib.request.urlopen(url, timeout=60) as response:
            body = response.read()
    except urllib.error.HTTPError as exc:
        sys.exit('ERROR: Galaxy returned HTTP %s for %s' % (exc.code, url))
    except urllib.error.URLError as exc:
        sys.exit('ERROR: cannot reach Galaxy at %s: %s' % (url, exc.reason))
    try:
        return json.loads(body)
    except json.JSONDecodeError:
        sys.exit('ERROR: Galaxy returned malformed JSON for %s' % (url,))


def list_versions(collection):
    """Return every published version entry, newest first.

    An unknown collection is reported as an empty list; every other API
    outcome stops the script. Each entry carries at least ``version`` and
    ``created_at``.
    """

    url = '%s/%s/versions/?limit=100' % (GALAXY_BASE, collection)
    versions = []
    while True:
        page = fetch_json(url)
        for entry in page.get('data') or []:
            version = entry.get('version')
            created_at = entry.get('created_at')
            if not isinstance(version, str) or not isinstance(created_at, str):
                sys.exit('ERROR: malformed Galaxy version entry at %s' % (url,))
            versions.append(entry)
        # Galaxy returns root-relative pagination links; resolve them
        # against the API origin. Anything that still does not point at
        # the Galaxy API is rejected rather than fetched.
        next_link = page.get('links', {}).get('next')
        if not next_link:
            break
        url = urllib.parse.urljoin(url, next_link)
        if not url.startswith(GALAXY_BASE):
            sys.exit('ERROR: unexpected pagination link %r from Galaxy' % (next_link,))
    return versions


def version_modules(collection, version):
    """Return the module names a published collection version ships."""

    detail = fetch_json('%s/%s/versions/%s/' % (GALAXY_BASE, collection, version))
    contents = (detail.get('metadata') or {}).get('contents') or []
    return sorted(
        entry['name'] for entry in contents
        if entry.get('content_type') == 'module' and isinstance(entry.get('name'), str)
    )


def build_history(collection, before):
    """Map each module to the earliest published version that shipped it.

    Only versions strictly earlier than ``before`` are considered, so a
    repair rerun of an already-published version does not feed itself as
    history. A repair rerun must also reproduce the original build:
    publications that happened after this version was published (for
    example a backport) are excluded by timestamp, so they cannot
    retroactively change which modules the original build treated as
    released.
    """

    limit = semver_key(before)
    entries = list_versions(collection)
    published_at = None
    for entry in entries:
        if entry['version'] == before:
            published_at = entry['created_at']
            break
    if published_at is not None:
        entries = [e for e in entries if e['created_at'] < published_at]
    history = {}
    # list_versions is newest-first; iterate oldest-first so the first
    # occurrence of a module is its earliest publishing version.
    for entry in sorted(
        (e for e in entries if semver_key(e['version']) < limit),
        key=lambda e: semver_key(e['version']),
    ):
        for name in version_modules(collection, entry['version']):
            history.setdefault(name, entry['version'])
    return history


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--collection', required=True,
                        help='Galaxy collection path, e.g. nvidia/infra_controller')
    parser.add_argument('--before', required=True,
                        help='Exclude this version and everything newer (strict X.Y.Z)')
    parser.add_argument('--output', required=True,
                        help='Path of the JSON map to write')
    args = parser.parse_args()

    try:
        history = build_history(args.collection, args.before)
    except ValueError as exc:
        sys.exit('ERROR: %s' % (exc,))

    with open(args.output, 'w') as f:
        json.dump(history, f, indent=2, sort_keys=True)
        f.write('\n')
    print('Collected %d previously released modules from Galaxy.' % len(history))


if __name__ == '__main__':
    main()
