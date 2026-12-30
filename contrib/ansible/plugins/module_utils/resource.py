# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

from __future__ import absolute_import, division, print_function
__metaclass__ = type

import re
import time
from urllib.parse import quote as urlquote

from ansible_collections.nvidia.infra_controller.plugins.module_utils.client import NicoClient
from ansible_collections.nvidia.infra_controller.plugins.module_utils.common import (
    camel_to_snake,
    snake_to_camel,
    convert_keys,
    OPAQUE_DICT_FIELDS,
)


def _to_api_key(field_map, key):
    """Return the API-side camelCase name for a snake_case argument key.

    Consults field_map first so acronym-heavy names (DPU, IB, SSH, …) round-trip
    correctly; falls back to generic snake_to_camel for everything else.
    """
    return field_map.get(key, snake_to_camel(key))


def _to_api_body(field_map, data, opaque_fields=None):
    """Recursively convert snake_case keys in an outbound payload to camelCase.

    Uses field_map to preserve OpenAPI acronym spellings. Keys listed in
    OPAQUE_DICT_FIELDS (global, e.g. 'labels') or opaque_fields (per-resource,
    e.g. 'annotations', 'values') are treated as opaque — their child keys are
    user-defined and must not be converted.
    """
    effective_opaque = OPAQUE_DICT_FIELDS if not opaque_fields else OPAQUE_DICT_FIELDS | opaque_fields
    if isinstance(data, dict):
        result = {}
        for k, v in data.items():
            api_key = _to_api_key(field_map, k)
            if api_key in effective_opaque or k in effective_opaque:
                result[api_key] = v
            else:
                result[api_key] = _to_api_body(field_map, v, opaque_fields)
        return result
    if isinstance(data, list):
        return [_to_api_body(field_map, item, opaque_fields) for item in data]
    return data


# Matches {someParam} placeholders in URL paths.
_PATH_PARAM_RE = re.compile(r'\{(\w+)\}')


def _resolve_path(path, module_params, org):
    """Substitute all {param} placeholders in a path using module params.

    {org} is replaced with the org value directly.
    Other placeholders like {allocationId} are resolved by converting the
    placeholder name to snake_case and looking it up in module_params.
    """
    def _replace(match):
        param_name = match.group(1)
        if param_name == 'org':
            return str(org)
        snake_name = camel_to_snake(param_name)
        value = module_params.get(snake_name)
        if value is None:
            return match.group(0)  # Leave unresolved
        return urlquote(str(value), safe='')

    return _PATH_PARAM_RE.sub(_replace, path)


def _assert_path_resolved(module, path):
    """Fail with a clear error if any {placeholder} remains unresolved."""
    unresolved = _PATH_PARAM_RE.findall(path)
    if unresolved:
        module.fail_json(
            msg='Missing required path parameter(s): %s. '
                'Provide %s to complete the request path.'
                % (', '.join('{%s}' % p for p in unresolved),
                   ', '.join(camel_to_snake(p) for p in unresolved)),
        )


def _prune_none(value):
    """Recursively drop None values from dicts (unset Ansible suboptions)."""
    if isinstance(value, dict):
        return {k: _prune_none(v) for k, v in value.items() if v is not None}
    if isinstance(value, list):
        return [_prune_none(item) for item in value]
    return value


def _values_differ(desired, existing):
    """Compare a user-provided value against the API response value.

    For simple types, does a direct comparison.  For lists of dicts
    (e.g., interfaces), compares only the keys the user provided —
    the API response includes read-only fields (id, status, created, etc.)
    that the user never specifies.
    """
    if isinstance(desired, dict) and isinstance(existing, dict):
        # Compare only the keys the user set — the API response includes
        # read-only fields (id, status, createdAt, …) the user never specifies.
        for k, v in desired.items():
            if _values_differ(v, existing.get(k)):
                return True
        return False
    if isinstance(desired, list) and isinstance(existing, list):
        if len(desired) != len(existing):
            return True
        for d_item, e_item in zip(desired, existing):
            if _values_differ(d_item, e_item):
                return True
        return False
    return desired != existing


def _init_base(obj, module, config):
    """Shared initialisation for all resource classes."""
    obj.module = module
    obj.config = config
    obj.client = NicoClient(module)
    obj.field_map = config.get('field_map', {})
    obj.opaque_fields = set(config.get('opaque_fields', []))


class CrudResource(object):
    """Base class for CRUD resource modules (state=present/absent)."""

    def __init__(self, module, config):
        _init_base(self, module, config)

        self.resource_path = config['resource_path']
        self.resource_item_path = config['resource_item_path']
        self.id_param = config.get('id_param', 'id')
        self.name_field = config.get('name_field', 'name')
        self.create_fields = config.get('create_schema_fields', [])
        self.update_fields = config.get('update_schema_fields', [])
        self.scope_fields = config.get('scope_fields', [])
        self.ready_statuses = config.get('ready_statuses', ['Ready'])
        self.error_statuses = config.get('error_statuses', ['Error'])
        self.no_create = config.get('no_create', False)
        self.no_wait = config.get('no_wait', False)
        self.create_method = config.get('create_method', 'POST')
        self.has_get_by_id = config.get('has_get_by_id', True)
        self.delete_body_fields = config.get('delete_body_fields', [])
        self.delete_query_fields = config.get('delete_query_fields', [])
        self.required_delete_fields = config.get('required_delete_fields', [])
        self.version_field = config.get('version_field')
        self.update_method = config.get('update_method', 'PATCH')
        self.required_create_fields = config.get('required_create_fields', [])
        self.oneof_alternatives = config.get('oneof_alternatives', [])
        # Item GET query parameters (attestation profile requires siteId).
        self.item_query_fields = config.get('item_query_fields', [])
        # Required fields and optional write controls accompany a real PATCH.
        self.required_patch_fields = config.get('required_patch_fields', [])
        self.patch_control_fields = config.get('patch_control_fields', [])

    def _resolve_collection_path(self):
        """Resolve all path parameters in the collection path."""
        path = _resolve_path(self.resource_path, self.module.params, self.client.org)
        _assert_path_resolved(self.module, path)
        return path

    def _resource_key(self):
        """ID for the item path. `id` wins; otherwise the path key itself.

        Attestation profiles are keyed by hardwareClass. A task that sets
        hardware_class and omits id still addresses that profile.
        """
        params = self.module.params
        resource_id = params.get('id')
        if resource_id:
            return resource_id
        alt = camel_to_snake(self.id_param or 'id')
        if alt != 'id':
            return params.get(alt)
        return None

    def _resolve_item_path(self, resource_id):
        """Resolve all path parameters in the item path, including the resource id."""
        params = dict(self.module.params)
        params[camel_to_snake(self.id_param)] = resource_id
        path = _resolve_path(self.resource_item_path, params, self.client.org)
        _assert_path_resolved(self.module, path)
        return path

    def _append_item_query(self, path):
        """Append query parameters the item GET declares."""
        query = {}
        for field in self.item_query_fields:
            val = self.module.params.get(field)
            if val is not None:
                query[_to_api_key(self.field_map, field)] = val
        if query:
            from urllib.parse import urlencode
            path = '%s?%s' % (path, urlencode(query, doseq=True))
        return path

    def _validate_delete_fields(self):
        """Fail when a field the DELETE contract requires is missing.

        Required delete query parameters (expected-machine/all siteId) and
        required delete body fields (firmware-config/host siteId, vendor,
        model) cannot be ``required=True`` in ARGUMENT_SPEC because they are
        unused on create, so they are validated here instead.
        """
        missing = [
            field for field in self.required_delete_fields
            if self.module.params.get(field) is None
        ]
        if missing:
            self.module.fail_json(
                msg='%s required to delete this resource: %s' % (
                    'Field is' if len(missing) == 1 else 'Fields are',
                    ', '.join(sorted(missing)),
                ),
            )
            return False
        return True

    def _append_delete_query(self, path):
        """Append DELETE query parameters to a resolved delete path."""
        query = {}
        for field in self.delete_query_fields:
            val = self.module.params.get(field)
            if val is not None:
                query[_to_api_key(self.field_map, field)] = val
        if query:
            from urllib.parse import urlencode
            path = '%s?%s' % (path, urlencode(query, doseq=True))
        return path

    def _delete_body(self):
        """Build the DELETE request body from the delete body fields."""
        if not self.delete_body_fields:
            return None
        raw_body = {}
        for field in self.delete_body_fields:
            val = self.module.params.get(field)
            if val is not None:
                raw_body[field] = val
        if raw_body:
            return _to_api_body(self.field_map, raw_body, self.opaque_fields)
        return None

    def run(self):
        state = self.module.params.get('state') or 'present'
        existing = self._find_existing()

        if state == 'present':
            self._handle_present(existing)
        elif state == 'absent':
            self._handle_absent(existing)

    def _find_existing(self):
        """Find an existing resource by id or by name within scope."""
        params = self.module.params

        # Direct lookup by id — only when the item path supports GET.
        # Some resources (e.g. allocation_constraint) have no GET on the item
        # path; fall through to list+filter for those.
        resource_id = self._resource_key()
        if resource_id and self.has_get_by_id:
            path = self._append_item_query(self._resolve_item_path(resource_id))
            return self.client.get(path)

        # Singleton sub-resource: no id, no name, update-only (no_create=True),
        # no item path. GET the collection path to read the current state.
        # Guard: only for no_create resources — regular collections with no item
        # path (e.g. credential_rotation) must NOT be treated as singletons.
        if self.no_create and not self.name_field and not resource_id and self.resource_path and not self.resource_item_path:
            path = self._resolve_collection_path()
            _assert_path_resolved(self.module, path)
            return self.client.get(path)

        # Lookup by name (list + filter)
        if not self.name_field:
            return None
        name = params.get(self.name_field)
        if not name:
            return None

        query_params = {}
        for field in self.scope_fields:
            val = params.get(field)
            if val:
                query_params[_to_api_key(self.field_map, field)] = val

        collection_path = self._resolve_collection_path()
        # Scope filters may be missing from response schemas (e.g. SshKey has
        # no parent group ID), so list_all must not drop those resources in
        # proxy mode; the response-side scope filter below applies the same
        # tolerance for direct API access.
        scope_keys = {_to_api_key(self.field_map, field) for field in self.scope_fields}
        resources = self.client.list_all(collection_path, params=query_params,
                                         allow_missing=scope_keys)
        camel_name_field = snake_to_camel(self.name_field)
        matches = [r for r in resources if r.get(camel_name_field) == name]

        # Also filter by scope fields on the response in case the API
        # doesn't filter server-side. Only apply when the response actually
        # contains the field — some resources (e.g., SshKey) don't include
        # the parent ID in their response schema.
        for field in self.scope_fields:
            val = params.get(field)
            if val:
                camel_field = _to_api_key(self.field_map, field)
                matches = [r for r in matches
                           if camel_field not in r or r.get(camel_field) == val]

        if len(matches) > 1:
            self.module.fail_json(
                msg='Found %d resources matching %s=%s. Use id to specify which one.' % (
                    len(matches), self.name_field, name,
                ),
            )
            return None
        return matches[0] if matches else None

    def _handle_present(self, existing):
        params = self.module.params
        wait = params.get('wait')
        if wait is None:
            wait = True
        wait_timeout = params.get('wait_timeout')
        if wait_timeout is None:
            wait_timeout = 600

        if existing:
            # Normalize to snake_case so nested structures (interfaces, labels)
            # match the user-supplied arg names before diffing.
            existing_snake = convert_keys(existing, camel_to_snake, self.opaque_fields)

            update_data = self._build_payload(self.update_fields)

            # Don't diff the version field — it's for concurrency control,
            # not a user-visible attribute.
            version_field = self.version_field
            update_data.pop(version_field, None) if version_field else None

            changes = {}
            for key, value in update_data.items():
                existing_value = existing_snake.get(key)
                if key in self.patch_control_fields:
                    continue
                # siteId selects the Site and is absent from the profile.
                # Its absence is not a write-only change.
                if key in self.item_query_fields and existing_value is None:
                    continue
                if value is not None and existing_value is None:
                    # Field provided by user but absent from the response — this
                    # is a write-only field (e.g. site_ids vs site_associations).
                    # We cannot compare it, so always include the user-provided
                    # value in the update payload.
                    changes[key] = value
                elif value is not None and existing_value is not None:
                    # Opaque dict fields (labels, annotations, …) hold
                    # user-defined maps: the user-supplied dict is the
                    # complete desired state, so compare exactly.
                    # _values_differ compares only the keys the user provided,
                    # which would hide removals of server-side keys.
                    if key in self.opaque_fields or key in OPAQUE_DICT_FIELDS:
                        differs = value != existing_value
                    else:
                        differs = _values_differ(value, existing_value)
                    if differs:
                        changes[key] = value

            if not changes:
                self.module.exit_json(
                    changed=False,
                    resource=existing_snake,
                    diff={'before': existing_snake, 'after': existing_snake},
                )
                return

            if self.module.check_mode:
                projected = dict(existing_snake)
                projected.update(changes)
                self.module.exit_json(
                    changed=True,
                    resource=existing_snake,
                    diff={'before': existing_snake, 'after': projected},
                )
                return

            # A real change still has to send the required fields and any
            # supplied write controls.
            # selection may already be in the diff; siteId is not, because
            # it was excluded above.
            for field in self.required_patch_fields + self.patch_control_fields:
                if field in changes or field == version_field:
                    continue
                val = update_data.get(field)
                if val is not None:
                    changes[field] = val

            # Inject the version from the existing resource if the API requires
            # it for optimistic concurrency control.
            if version_field:
                version_value = existing_snake.get(version_field)
                if version_value:
                    changes[version_field] = version_value

            # PUT replaces the whole representation: send the full desired
            # state, preserving unchanged fields from the existing resource —
            # a partial PUT can reset omitted fields or be rejected for
            # omitting unchanged required ones. PATCH keeps the diff only.
            if self.update_method == 'PUT':
                changes = {}
                for field in self.update_fields:
                    val = self.module.params.get(field)
                    if val is not None:
                        changes[field] = _prune_none(val)
                    elif existing_snake.get(field) is not None:
                        changes[field] = existing_snake[field]
                if not changes:
                    changes = update_data

            # field_map preserves acronym spellings (e.g. fallbackDPUSerialNumbers).
            camel_changes = _to_api_body(self.field_map, changes, self.opaque_fields)

            # Prefer the user-supplied id: resources keyed by a non-ID item
            # placeholder (machine_health_report is keyed by {source}) have no
            # id field in their response.
            resource_id = self._resource_key() or existing.get('id')
            path = self._resolve_item_path(resource_id) if self.resource_item_path else self._resolve_collection_path()
            _assert_path_resolved(self.module, path)
            if self.update_method == 'PUT':
                result = self.client.put(path, camel_changes)
            else:
                result = self.client.update(path, camel_changes)

            if wait and not self.no_wait and self._should_wait(result):
                result = self._wait_for_ready(result, wait_timeout)

            after = convert_keys(result, camel_to_snake, self.opaque_fields) if result else {}
            self.module.exit_json(
                changed=True,
                resource=after,
                diff={'before': existing_snake, 'after': after},
            )
        else:
            if self.no_create:
                # Update-only resources with no list/GET (e.g. machine_power)
                # bypass the create branch and PATCH directly.  When the module
                # has an item path and the user supplied id, target the item
                # endpoint even when it has no GET to confirm existence first
                # (e.g. allocation_constraint); id addressing must not depend
                # on the resource being fire-and-forget.
                resource_id = self.module.params.get('id')
                item_targeted = bool(resource_id) and bool(self.resource_item_path)
                if self.update_fields and (self.no_wait or item_targeted):
                    update_data = self._build_payload(self.update_fields)
                    camel_payload = _to_api_body(self.field_map, update_data, self.opaque_fields)
                    if self.module.check_mode:
                        self.module.exit_json(changed=True, resource={},
                                              diff={'before': {}, 'after': {}})
                        return
                    if item_targeted:
                        path = self._resolve_item_path(resource_id)
                    else:
                        path = self._resolve_collection_path()
                    result = self.client.update(path, camel_payload)
                    after = convert_keys(result, camel_to_snake, self.opaque_fields) if result else {}
                    self.module.exit_json(changed=True, resource=after,
                                          diff={'before': {}, 'after': after})
                    return
                self.module.fail_json(
                    msg='Resource not found. This resource type does not support creation; id is required.',
                )
                return

            # A user-supplied id targets one specific existing resource. Fail
            # rather than create when the create cannot honor it: with an item
            # GET the lookup already ran and found nothing, and without one
            # the id cannot resolve at all — creating would ignore the id and
            # add a new resource on every run (measured-boot trusted-profile).
            # Creates that accept the id (VPC takes a user-specified UUID) are
            # exempt: the created resource carries the id, so retries are
            # idempotent.
            if self.module.params.get('id') and self.resource_item_path:
                id_honored_by_create = (
                    'id' in self.create_fields
                    or camel_to_snake(self.id_param) in self.create_fields
                )
                if not id_honored_by_create:
                    if self.has_get_by_id:
                        self.module.fail_json(
                            msg='Resource with id %s not found; refusing to create '
                                'a new resource. Omit id to create.'
                                % self.module.params.get('id'),
                        )
                        return
                    self.module.fail_json(
                        msg='id is set but this resource cannot be looked up by '
                            'id (no GET on the item path); refusing to create a '
                            'new resource. Omit id to create, or manage the '
                            'resource without id.',
                    )
                    return

            # Validate required create fields before sending — catches missing
            # required params as a module error rather than an opaque API 422.
            missing = [f for f in self.required_create_fields
                       if self.module.params.get(f) is None]
            if missing:
                self.module.fail_json(
                    msg='The following fields are required to create this resource: %s'
                        % ', '.join(missing),
                )
                return

            # A flattened oneOf schema cannot mark alternative-specific fields
            # required, so enforce the exactly-one-alternative contract here:
            # the payload must fully provide at least one alternative's fields.
            if self.oneof_alternatives:
                complete = any(
                    all(self.module.params.get(f) is not None for f in alternative)
                    for alternative in self.oneof_alternatives
                )
                if not complete:
                    self.module.fail_json(
                        msg='Provide exactly one of the following to create this resource: %s'
                            % ' or '.join(
                                ', '.join(alternative) for alternative in self.oneof_alternatives
                            ),
                    )
                    return

            create_data = self._build_payload(self.create_fields)
            create_body = _to_api_body(self.field_map, create_data, self.opaque_fields)

            if self.module.check_mode:
                self.module.exit_json(
                    changed=True,
                    resource={},
                    diff={'before': {}, 'after': {}},
                )
                return

            collection_path = self._resolve_collection_path()
            if self.create_method == "PUT":
                result = self.client.put(collection_path, create_body)
            else:
                result = self.client.create(collection_path, create_body)

            if wait and not self.no_wait and self._should_wait(result):
                result = self._wait_for_ready(result, wait_timeout)

            after = convert_keys(result, camel_to_snake, self.opaque_fields) if result else {}
            self.module.exit_json(
                changed=True,
                resource=after,
                diff={'before': {}, 'after': after},
            )

    def _handle_absent(self, existing):
        if not existing:
            # No GET endpoint — cannot confirm existence before deleting.
            # Treat a 404 response as "already absent" — but only when the
            # existence lookup actually ran: a name_field module called with
            # only id (and no GET-by-id) looked up nothing, so skipping the
            # delete here would report success while the resource exists.
            can_probe = (
                (self.has_get_by_id and self._resource_key())
                or (self.name_field and self.module.params.get(self.name_field))
                # A no_create singleton is probed by GETting the collection
                # path in _find_existing; a 404 there means already absent.
                or (self.no_create and not self.name_field
                    and not self.module.params.get('id')
                    and self.resource_path and not self.resource_item_path)
            )
            if can_probe:
                self.module.exit_json(changed=False)
                return
            if self.module.check_mode:
                self.module.exit_json(changed=True, diff={'before': {}, 'after': {}})
                return
            # Prefer the item endpoint keyed by the user-supplied id; only
            # fall back to the collection path when no item path exists.
            resource_id = self._resource_key()
            if resource_id and self.resource_item_path:
                path = self._resolve_item_path(resource_id)
            else:
                path = _resolve_path(self.resource_item_path or self.resource_path,
                                     self.module.params, self.client.org)
            _assert_path_resolved(self.module, path)
            if not self._validate_delete_fields():
                return
            path = self._append_delete_query(path)
            _body, delete_status = self.client.delete(path, data=self._delete_body())
            if delete_status == 404:
                # The blind delete found nothing: not a change.
                self.module.exit_json(changed=False, diff={'before': {}, 'after': {}})
                return
            self.module.exit_json(changed=True, diff={'before': {}, 'after': {}})
            return

        # If the resource is already being deleted (Terminating, Deleting, etc.),
        # don't issue another DELETE — just wait for it to finish.
        status = existing.get('status', '')
        already_deleting = status in ('Terminating', 'Terminated', 'Deleting')

        if already_deleting:
            wait = self.module.params.get('wait')
            if wait is None:
                wait = True
            wait_timeout = self.module.params.get('wait_timeout')
            if wait_timeout is None:
                wait_timeout = 600
            if wait:
                resource_id = self._resource_key() or existing.get('id')
                # Polling GETs the item path; skip it when the item path has
                # no GET to poll.
                if self.has_get_by_id:
                    self._wait_for_deleted(resource_id, wait_timeout)
            self.module.exit_json(changed=False)
            return

        before = convert_keys(existing, camel_to_snake, self.opaque_fields)
        if self.module.check_mode:
            self.module.exit_json(
                changed=True,
                diff={'before': before, 'after': {}},
            )
            return

        # Prefer the user-supplied id: resources keyed by a non-ID item
        # placeholder (machine_health_report is keyed by {source}) have no id
        # field in their response.
        resource_id = self._resource_key() or existing.get('id')
        # Fall back to the collection path when no item path exists (a
        # singleton found through the collection GET, or a collection-only
        # resource found by name) — resolving an empty item path would send
        # DELETE to the bare API URL.
        path = self._resolve_item_path(resource_id) if self.resource_item_path else self._resolve_collection_path()

        if not self._validate_delete_fields():
            return
        path = self._append_delete_query(path)
        self.client.delete(path, data=self._delete_body())

        wait = self.module.params.get('wait')
        if wait is None:
            wait = True
        wait_timeout = self.module.params.get('wait_timeout')
        if wait_timeout is None:
            wait_timeout = 600
        # Polling GETs the item path; skip it when the item path has no GET
        # to poll.
        if wait and self.has_get_by_id:
            self._wait_for_deleted(resource_id, wait_timeout)

        self.module.exit_json(
            changed=True,
            diff={'before': before, 'after': {}},
        )

    def _should_wait(self, result):
        """Check whether we need to poll for the resource to become ready.

        Returns False if the result is missing, has no status field, or is
        already in a ready state.
        """
        if not result:
            return False
        status = result.get('status')
        if status is None:
            return False
        return status not in self.ready_statuses

    def _build_payload(self, fields):
        """Build a payload dict from module params for the given field list."""
        payload = {}
        for field in fields:
            val = self.module.params.get(field)
            if val is not None:
                payload[field] = _prune_none(val)
        return payload

    def _wait_for_ready(self, resource, timeout):
        """Poll until resource reaches a ready or error status."""
        if not self.has_get_by_id or not self.resource_item_path:
            # Nothing to poll: the item path has no GET (or does not exist).
            return resource
        # Prefer the response's id; resources keyed by a non-ID item
        # placeholder (machine_health_report is keyed by {source}) may not
        # return one, so fall back to the user-supplied id.
        resource_id = resource.get('id') or self._resource_key()
        path = self._append_item_query(self._resolve_item_path(resource_id))
        deadline = time.time() + timeout
        poll_interval = 5

        while time.time() < deadline:
            current = self.client.get(path)
            if current is None:
                self.module.fail_json(msg='Resource %s disappeared while waiting' % resource_id)
                return resource

            status = current.get('status', '')
            if status in self.ready_statuses:
                return current
            if status in self.error_statuses:
                self.module.fail_json(
                    msg='Resource %s reached error status: %s' % (resource_id, status),
                    resource=convert_keys(current, camel_to_snake, self.opaque_fields),
                )
                return current

            time.sleep(poll_interval)

        self.module.fail_json(
            msg='Timed out waiting for resource %s to become ready (status: %s)' % (
                resource_id, resource.get('status', 'unknown'),
            ),
        )
        return resource

    def _wait_for_deleted(self, resource_id, timeout):
        """Poll until resource returns 404."""
        if not self.has_get_by_id or not self.resource_item_path:
            # Nothing to poll: the item path has no GET (or does not exist).
            return
        path = self._append_item_query(self._resolve_item_path(resource_id))
        deadline = time.time() + timeout
        poll_interval = 5

        while time.time() < deadline:
            result = self.client.get(path)
            if result is None:
                return
            time.sleep(poll_interval)

        self.module.fail_json(
            msg='Timed out waiting for resource %s to be deleted' % resource_id,
        )


class InfoResource(object):
    """Base class for _info (read-only) modules."""

    def __init__(self, module, config):
        _init_base(self, module, config)
        self.resource_path = config['resource_path']
        self.resource_item_path = config.get('resource_item_path')
        self.id_param = config.get('id_param', 'id')
        self.filter_fields = config.get('filter_fields', [])
        self.item_filter_fields = config.get('item_filter_fields', [])
        self.list_is_object = config.get('list_is_object', False)

    def run(self):
        params = self.module.params
        resource_id = params.get('id')

        if resource_id and self.resource_item_path:
            item_params = dict(params)
            item_params[camel_to_snake(self.id_param)] = resource_id
            path = _resolve_path(
                self.resource_item_path, item_params, self.client.org,
            )
            _assert_path_resolved(self.module, path)
            # Only filters the item GET operation declares may accompany an
            # id.  The item endpoint does not consume collection-only filters,
            # so forwarding one could not enforce the requested filter and
            # might return a resource the caller meant to exclude.  An
            # optional collection-only filter is therefore rejected; a
            # required one is dropped because the caller cannot omit it, and
            # ``id`` is the lookup parameter rather than a filter.  Filters
            # that resolve into item path placeholders are still allowed.
            path_fields = {
                camel_to_snake(placeholder)
                for placeholder in re.findall(r'{([^}]+)}', self.resource_item_path)
                if placeholder != 'org'
            }
            arg_spec = getattr(self.module, 'argument_spec', None) or {}
            for field in self.filter_fields:
                if field == 'id' or field in self.item_filter_fields or field in path_fields:
                    continue
                if params.get(field) is None:
                    continue
                if arg_spec.get(field, {}).get('required'):
                    continue
                self.module.fail_json(
                    msg="Parameter '%s' cannot be combined with id; it is only "
                        'supported when listing resources' % field,
                )
                return
            # Forward item-declared filter fields on item GETs — some APIs
            # require scope parameters (e.g. siteId) even on single-resource
            # lookups.  doseq keeps list-valued filters as repeated query
            # parameters.
            item_query = {}
            for field in self.item_filter_fields:
                val = params.get(field)
                if val is not None:
                    item_query[_to_api_key(self.field_map, field)] = val
            if item_query:
                from urllib.parse import urlencode
                path = '%s?%s' % (path, urlencode(item_query, doseq=True))
            result = self.client.get(path)
            if result is None:
                self.module.fail_json(msg='Resource with id %s not found' % resource_id)
                return
            self.module.exit_json(
                changed=False,
                resource=convert_keys(result, camel_to_snake, self.opaque_fields),
            )
        else:
            query_params = {}
            for field in self.filter_fields:
                val = params.get(field)
                if val is not None:
                    query_params[_to_api_key(self.field_map, field)] = val

            collection_path = _resolve_path(
                self.resource_path, params, self.client.org,
            )
            _assert_path_resolved(self.module, collection_path)
            if self.list_is_object:
                # The collection GET returns one object, including a cursor
                # page. A numbered list_all would send pageNumber and 400.
                if query_params:
                    from urllib.parse import urlencode
                    collection_path = '%s?%s' % (
                        collection_path, urlencode(query_params, doseq=True),
                    )
                result = self.client.get(collection_path)
                if result is None:
                    self.module.fail_json(msg='Resource not found')
                    return
                self.module.exit_json(
                    changed=False,
                    resource=convert_keys(result, camel_to_snake, self.opaque_fields),
                )
                return
            results = self.client.list_all(collection_path, params=query_params)
            self.module.exit_json(
                changed=False,
                resources=[convert_keys(r, camel_to_snake, self.opaque_fields) for r in results],
            )


class ActionResource(object):
    """Base class for action modules (validation, power control, firmware updates)."""

    def __init__(self, module, config):
        _init_base(self, module, config)
        self.collection_path = config['resource_path']
        self.item_path = config.get('resource_item_path')
        self.method = config.get('method', 'PATCH')
        self.body_fields = config.get('body_fields', [])
        self.query_fields = config.get('query_fields', [])
        self.id_param = config.get('id_param', 'id')
        self.required_body_fields = config.get('required_body_fields', [])

    def run(self):
        params = self.module.params
        resource_id = params.get('id')

        if resource_id and self.item_path:
            item_params = dict(params)
            item_params[camel_to_snake(self.id_param)] = resource_id
            path = _resolve_path(self.item_path, item_params, self.client.org)
        else:
            path = _resolve_path(self.collection_path, params, self.client.org)
        _assert_path_resolved(self.module, path)

        if self.method == 'GET':
            # Build query string into path for read-only actions (e.g., validation)
            query_parts = []
            for field in self.query_fields:
                val = params.get(field)
                if val is not None:
                    query_parts.append('%s=%s' % (
                        urlquote(_to_api_key(self.field_map, field), safe=''),
                        urlquote(str(val), safe=''),
                    ))
            if query_parts:
                path = '%s?%s' % (path, '&'.join(query_parts))
            result = self.client.get(path)
            if result is None:
                # A 404 here means the action target does not exist; exiting
                # with an empty result would report success for a wrong or
                # missing target.
                self.module.fail_json(msg='Action endpoint %s returned 404' % path)
                return
            self.module.exit_json(
                changed=False,
                result=convert_keys(result, camel_to_snake, self.opaque_fields) if result else {},
            )
        else:
            missing = [f for f in self.required_body_fields if params.get(f) is None]
            if missing:
                self.module.fail_json(
                    msg='The following fields are required for this action: %s' % ', '.join(missing),
                )
                return
            if self.module.check_mode:
                self.module.exit_json(changed=True, result={})
                return
            body = {}
            for field in self.body_fields:
                val = params.get(field)
                if val is not None:
                    # Prune None suboptions like _build_payload does —
                    # AnsibleModule sets omitted suboption keys to None, and
                    # sending null for them can be rejected or reset the field.
                    body[field] = _prune_none(val)
            request_body = _to_api_body(self.field_map, body, self.opaque_fields)
            result = self.client.update(path, request_body)
            self.module.exit_json(
                changed=True,
                result=convert_keys(result, camel_to_snake, self.opaque_fields) if result else {},
            )


class BatchResource(object):
    """Base class for batch-create-only modules (e.g., instance_batch)."""

    def __init__(self, module, config):
        _init_base(self, module, config)
        self.resource_path = config['resource_path']
        self.create_fields = config.get('create_schema_fields', [])

    def run(self):
        params = self.module.params
        raw_body = {}
        for field in self.create_fields:
            val = params.get(field)
            if val is not None:
                # Prune None suboptions like _build_payload does —
                # AnsibleModule sets omitted suboption keys to None, and
                # sending null for them can be rejected or reset the field.
                raw_body[field] = _prune_none(val)

        create_body = _to_api_body(self.field_map, raw_body, self.opaque_fields)

        if self.module.check_mode:
            self.module.exit_json(changed=True, resources=[])
            return

        collection_path = _resolve_path(
            self.resource_path, params, self.client.org,
        )
        _assert_path_resolved(self.module, collection_path)
        result = self.client.create(collection_path, create_body)
        if not isinstance(result, list):
            result = [result] if result else []

        self.module.exit_json(
            changed=True,
            resources=[convert_keys(r, camel_to_snake, self.opaque_fields) for r in result],
        )
