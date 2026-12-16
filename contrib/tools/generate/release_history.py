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
from datetime import datetime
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
        # An explicit empty list is a valid page; a response missing the
        # fields is not — accepting it would silently publish an empty
        # history and stamp released modules with the current version.
        data = page.get('data')
        links = page.get('links')
        if not isinstance(data, list) or not isinstance(links, dict):
            sys.exit('ERROR: malformed Galaxy versions page at %s' % (url,))
        for entry in data:
            version = entry.get('version')
            created_at = entry.get('created_at')
            if not isinstance(version, str) or not isinstance(created_at, str):
                sys.exit('ERROR: malformed Galaxy version entry at %s' % (url,))
            versions.append(entry)
        # Galaxy returns root-relative pagination links and uses an
        # explicit null to mark the last page; a missing or non-string
        # `next` is malformed (accepting it as a terminator could omit
        # older pages and stamp released modules with the current
        # version). Links are resolved against the API origin, and
        # anything that still does not point at the Galaxy API is
        # rejected rather than fetched.
        if 'next' not in links:
            sys.exit('ERROR: Galaxy versions page at %s has no next link' % (url,))
        next_link = links['next']
        if next_link is None:
            break
        if not isinstance(next_link, str) or not next_link:
            sys.exit('ERROR: malformed pagination link %r from Galaxy' % (next_link,))
        url = urllib.parse.urljoin(url, next_link)
        if not url.startswith(GALAXY_BASE):
            sys.exit('ERROR: unexpected pagination link %r from Galaxy' % (next_link,))
    return versions


def version_modules(collection, version):
    """Return the module names a published collection version ships."""

    detail = fetch_json('%s/%s/versions/%s/' % (GALAXY_BASE, collection, version))
    metadata = detail.get('metadata')
    contents = metadata.get('contents') if isinstance(metadata, dict) else None
    if not isinstance(contents, list):
        sys.exit('ERROR: Galaxy version detail for %s is missing metadata.contents'
                 % (version,))
    modules = []
    for entry in contents:
        name = entry.get('name') if isinstance(entry, dict) else None
        content_type = entry.get('content_type') if isinstance(entry, dict) else None
        if not isinstance(name, str) or not isinstance(content_type, str):
            # An entry without a usable name or content_type must not be
            # silently dropped: a dropped module entry would wrongly stamp
            # a released module with the current version.
            sys.exit('ERROR: malformed content entry in Galaxy version %s' % (version,))
        if content_type == 'module':
            modules.append(name)
    return sorted(modules)


def parse_timestamp(value):
    """Parse a Galaxy timestamp into a comparable datetime.

    Galaxy renders microseconds with variable width — a zero-microsecond
    instant has no fraction at all — so the raw strings do not sort
    chronologically and must be parsed before comparison.
    """

    return datetime.fromisoformat(value.replace('Z', '+00:00'))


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
        cutoff = parse_timestamp(published_at)
        entries = [
            e for e in entries if parse_timestamp(e['created_at']) < cutoff
        ]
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
