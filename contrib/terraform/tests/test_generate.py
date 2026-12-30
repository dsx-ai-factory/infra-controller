# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""Unit tests for the Terraform provider generator backend."""

import os

import pytest

from common import (
    load_spec,
    camel_to_snake,
    classify_read,
    detect_nested_resource_key,
    group_paths_by_tag,
    analyze_resource,
)
from backends.terraform import (
    analyze_field,
    generate,
    go_path_params,
    safe_format,
    safe_tf_name,
    snake_to_pascal,
    tag_to_resource_name,
)
from backends.terraform_config import (SKIP_PATHS, SKIP_TAGS, TAG_TO_RESOURCE,
                                        READ_ONLY_TAGS, RESOURCE_OVERRIDES,
                                        PATH_TAG_OVERRIDES)


class TestNameHelpers:
    def test_snake_to_pascal(self):
        assert snake_to_pascal('vpc_peering') == 'VpcPeering'

    def test_tag_to_resource_name_mapped(self):
        assert tag_to_resource_name('SSH Key Group') == 'ssh_key_group'

    def test_tag_to_resource_name_default(self):
        assert tag_to_resource_name('Allocation Constraint') == 'allocation_constraint'

    def test_safe_tf_name_reserved(self):
        assert safe_tf_name('count') == 'count_value'

    def test_safe_tf_name_plain(self):
        assert safe_tf_name('name') == 'name'


class TestSafeFormat:
    def test_template_brace_escapes_resolve(self):
        assert safe_format('func f() {{ return 0 }}', x=1) == 'func f() { return 0 }'

    def test_placeholder_substitution(self):
        assert safe_format('type {rp}Resource struct {{}}', rp='Vpc') == 'type VpcResource struct {}'

    def test_substituted_go_braces_survive_verbatim(self):
        # Regression: nested Go type expressions like AttrTypes()}} must not
        # be collapsed by the template's }} unescaping.
        value = 'types.ListType{ElemType: types.ObjectType{AttrTypes: XAttrTypes()}}'
        assert safe_format('{expr},', expr=value) == value + ','

    def test_placeholder_and_escape_adjacent(self):
        assert safe_format('&{rp}Resource{{}}', rp='Vpc') == '&VpcResource{}'


class TestAnalyzeField:
    def test_string(self):
        f = analyze_field('name', {'type': 'string'}, {}, 'Vpc', ['name'])
        assert f['go_type'] == 'types.String'
        assert f['tf_attr_type'] == 'string'
        assert f['required'] is True

    def test_integer(self):
        f = analyze_field('port', {'type': 'integer'}, {}, 'Vpc', [])
        assert f['go_type'] == 'types.Int64'
        assert f['tf_attr_type'] == 'int64'

    def test_string_map(self):
        f = analyze_field('labels', {'type': 'object', 'additionalProperties': {'type': 'string'}}, {}, 'Vpc', [])
        assert f['tf_attr_type'] == 'map_string'

    def test_nested_object(self):
        schema = {'type': 'object', 'properties': {'name': {'type': 'string'}}}
        f = analyze_field('spec', schema, {}, 'Vpc', [])
        assert f['tf_attr_type'] == 'single_nested'
        assert f['nested_type_name'] == 'VpcSpec'
        assert [sf['snake_name'] for sf in f['sub_fields']] == ['name']

    def test_list_of_objects(self):
        schema = {'type': 'array', 'items': {'type': 'object', 'properties': {'id': {'type': 'string'}}}}
        f = analyze_field('items', schema, {}, 'Vpc', [])
        assert f['tf_attr_type'] == 'list_nested'
        assert f['nested_type_name'] == 'VpcItemsItem'

    def test_read_only_flag(self):
        f = analyze_field('created', {'type': 'string', 'readOnly': True}, {}, 'Vpc', [])
        assert f['read_only'] is True


class TestGoPathParams:
    def test_org_excluded(self):
        info = {'id_param': 'id'}
        assert go_path_params('/v2/org/{org}/nico/vpc/{vpcId}', info) == \
            'map[string]string{"vpcId": data.VpcId.ValueString()}'

    def test_id_param_uses_id(self):
        info = {'id_param': 'id'}
        assert go_path_params('/v2/org/{org}/nico/vpc/{id}', info) == \
            'map[string]string{"id": data.Id.ValueString()}'

    def test_empty(self):
        assert go_path_params('', {'id_param': 'id'}) == 'map[string]string{}'


def _obj(props, required=None):
    schema = {'type': 'object', 'properties': props}
    if required is not None:
        schema['required'] = required
    return schema


def _resp(tags, schema):
    return {
        'tags': tags,
        'responses': {'200': {'content': {'application/json': {'schema': schema}}}},
    }


def _spec():
    """Minimal spec with one writable+readable resource and one read-only tag."""
    vpc_item = _obj({
        'id': {'type': 'string', 'readOnly': True},
        'name': {'type': 'string'},
    })
    return {
        'info': {'version': '2.9.0'},
        'tags': [
            {'name': 'VPC', 'description': 'Virtual private clouds.'},
            {'name': 'Audit', 'description': 'Audit records.'},
        ],
        'paths': {
            '/v2/org/{org}/nico/vpc': {
                'get': _resp(['VPC'], {'type': 'array', 'items': vpc_item}),
                'post': {
                    'tags': ['VPC'],
                    'requestBody': {'content': {'application/json': {'schema': _obj(
                        {'name': {'type': 'string'}}, required=['name'],
                    )}}},
                    'responses': {'201': {'content': {'application/json': {'schema': _obj(
                        {'id': {'type': 'string'}},
                    )}}}},
                },
            },
            '/v2/org/{org}/nico/vpc/{id}': {
                'get': {
                    'tags': ['VPC'],
                    'responses': {'200': {'content': {'application/json': {'schema': vpc_item}}}},
                },
                'delete': {'tags': ['VPC'], 'responses': {'204': {}}},
            },
            '/v2/org/{org}/nico/audit': {
                'get': _resp(['Audit'], {'type': 'array', 'items': _obj({'id': {'type': 'string'}})}),
            },
            # Unscoped writable resource: exercises the passthrough
            # ImportState (no `strings` import).
            '/v2/org/{org}/nico/rule': {
                'get': _resp(['Rule'], {'type': 'array', 'items': _obj({'id': {'type': 'string'}})}),
                'post': {
                    'tags': ['Rule'],
                    'requestBody': {'content': {'application/json': {'schema': _obj(
                        {'name': {'type': 'string'}}, required=['name'],
                    )}}},
                    'responses': {'201': {'content': {'application/json': {'schema': _obj(
                        {'id': {'type': 'string'}},
                    )}}}},
                },
            },
            # Skipped path must not produce any provider surface.
            '/v2/org/{org}/nico/vpc/{vpcId}/virtualization': {
                'patch': {'tags': ['VPC'], 'responses': {'204': {}}},
            },
        },
    }


class TestGenerate:
    def _run(self, tmp_path, spec=None):
        root = str(tmp_path)
        out = os.path.join(root, 'tf-out')
        generated = generate(spec or _spec(), out)
        return root, out, generated

    def test_generates_resource_and_datasource_files(self, tmp_path):
        root, out, generated = self._run(tmp_path)
        assert generated == sorted(generated)
        assert 'resource_vpc.go' in generated
        assert 'data_source_vpc.go' in generated
        assert 'data_source_audit.go' in generated
        assert 'resources_registry.go' in generated

    def test_read_only_tag_yields_data_source_only(self, tmp_path):
        root, out, generated = self._run(tmp_path)
        assert not os.path.exists(os.path.join(out, 'resource_audit.go'))

    def test_skipped_paths_produce_no_files(self, tmp_path):
        # The fixture carries a GET, so only the SKIP_PATHS exclusion
        # suppresses it — removing the exclusion would emit a data source
        # and fail this assertion (the write-only policy alone must not
        # mask a stale exclusion).
        spec = _spec()
        spec['paths']['/v2/org/{org}/nico/vpc/{vpcId}/virtualization'] = {
            'get': _resp(['VPC'], {'type': 'array', 'items': _obj({'id': {'type': 'string'}})}),
            'patch': {'tags': ['VPC'], 'responses': {'204': {}}},
        }
        root, out, generated = self._run(tmp_path, spec)
        assert not any('virtualization' in g for g in generated)

    def test_stale_generated_files_removed(self, tmp_path):
        root, out, generated = self._run(tmp_path)
        stale = os.path.join(out, 'resource_gone.go')
        with open(stale, 'w') as f:
            f.write('// stale')
        self._run(tmp_path)
        assert not os.path.exists(stale)

    def test_dry_run_writes_nothing(self, tmp_path, capsys):
        out = str(tmp_path / 'tf-out')
        # root is passed to prove the backend tolerates it (the CLI always
        # sends it), even though the Terraform backend ignores it.
        generate(_spec(), out, root=str(tmp_path), dry_run=True)
        assert not os.path.exists(out)
        assert 'resource_vpc.go' in capsys.readouterr().out

    def test_resource_file_imports_trimmed(self, tmp_path):
        """Unused imports are omitted, and scoped resources keep theirs.

        vpc is a scoped resource (scope_fields in RESOURCE_OVERRIDES), so its
        composite-ID ImportState needs `strings`; rule is unscoped and must
        not import it. Neither has nested attributes, so neither imports
        `attr` or `basetypes`.
        """
        root, out, generated = self._run(tmp_path)
        with open(os.path.join(out, 'resource_vpc.go')) as f:
            vpc_code = f.read()
        with open(os.path.join(out, 'resource_rule.go')) as f:
            rule_code = f.read()
        assert '"strings"' in vpc_code
        assert '"strings"' not in rule_code
        for code in (vpc_code, rule_code):
            assert '"github.com/hashicorp/terraform-plugin-framework/attr"' not in code
            assert '"github.com/hashicorp/terraform-plugin-framework/types/basetypes"' not in code

    def test_registry_references_all_types(self, tmp_path):
        root, out, generated = self._run(tmp_path)
        with open(os.path.join(out, 'resources_registry.go')) as f:
            code = f.read()
        assert 'NewVpcResource,' in code
        assert 'NewAuditDataSource,' in code
        assert 'NewVpcDataSource,' in code

    def test_write_only_tag_produces_no_files(self, tmp_path):
        """A tag whose only operations are writes is an imperative action,
        not a Terraform resource: applying it would run the action on create
        and then fail destroy. It must generate nothing.
        """
        spec = _spec()
        spec['paths']['/v2/org/{org}/nico/machine/{machineId}/decommission'] = {
            'post': {'tags': ['Machine Decommission'], 'responses': {'204': {}}},
        }
        root, out, generated = self._run(tmp_path, spec)
        assert not any('decommission' in g for g in generated)

    def test_create_only_field_requires_replacement(self, tmp_path):
        """Changing a create-only field must plan a replacement, not an
        in-place update whose body cannot carry the field.
        """
        spec = _spec()
        spec['paths']['/v2/org/{org}/nico/vpc']['post']['requestBody']['content']['application/json']['schema'] = _obj(
            {'name': {'type': 'string'}, 'immutable_owner': {'type': 'string'}}, required=['name', 'immutable_owner'],
        )
        # name is updatable; immutable_owner is create-only.
        spec['paths']['/v2/org/{org}/nico/vpc/{id}']['patch'] = {
            'tags': ['VPC'],
            'requestBody': {'content': {'application/json': {'schema': _obj({'name': {'type': 'string'}})}}},
            'responses': {'200': {'content': {'application/json': {'schema': _obj(
                {'id': {'type': 'string'}, 'name': {'type': 'string'}},
            )}}}},
        }
        root, out, generated = self._run(tmp_path, spec)
        with open(os.path.join(out, 'resource_vpc.go')) as f:
            code = f.read()
        assert 'stringplanmodifier.RequiresReplace()' in code
        attrs = code.split('"immutable_owner": schema.StringAttribute{')[1].split('},')[0]
        assert 'RequiresReplace' in attrs
        name_attrs = code.split('"name": schema.StringAttribute{')[1].split('},')[0]
        assert 'RequiresReplace' not in name_attrs

    def test_path_param_required_with_replacement(self, tmp_path):
        """Scope/path parameters address the resource: required, and changing
        one identifies a different resource.
        """
        root, out, generated = self._run(tmp_path)
        with open(os.path.join(out, 'resource_vpc.go')) as f:
            code = f.read()
        attrs = code.split('"site_id": schema.StringAttribute{')[1].split('},')[0]
        compact = ''.join(attrs.split())
        assert 'Required:true' in compact
        assert 'RequiresReplace' in attrs

    def test_list_data_source_exposes_items(self, tmp_path):
        """List-capable data sources must return their results through a
        computed `items` attribute instead of discarding them.
        """
        root, out, generated = self._run(tmp_path)
        with open(os.path.join(out, 'data_source_audit.go')) as f:
            code = f.read()
        assert '"items": schema.ListNestedAttribute{' in code
        assert 'data.Items = lv_items' in code
        assert 'func AuditDsItemAttrTypes() map[string]attr.Type {' in code

    def test_list_filters_null_checked(self, tmp_path):
        """Unset filters must not be sent as empty query values."""
        spec = _spec()
        spec['paths']['/v2/org/{org}/nico/audit']['get']['parameters'] = [{
            'name': 'source', 'in': 'query', 'schema': {'type': 'string'},
            'description': 'Filter by source.',
        }]
        root, out, generated = self._run(tmp_path, spec)
        with open(os.path.join(out, 'data_source_audit.go')) as f:
            code = f.read()
        # The Set must sit inside the null/unknown guard: without it, an
        # unset filter is sent as an empty query value.
        assert ('if !data.Source.IsNull() && !data.Source.IsUnknown() && data.Source.ValueString() != "" '
                '{ queryParams.Set("source", data.Source.ValueString()) }') in code

    def test_item_id_placeholder_not_an_input(self, tmp_path):
        """The item-ID placeholder is substituted from the computed `id`, so
        it must not surface as a required input attribute (the documented
        configuration does not set it).
        """
        # Use the real VPC placeholder ({vpcId}, not {id}) so the test
        # fails if the exclusion only covers a literal {id}.
        spec = _spec()
        item = spec['paths'].pop('/v2/org/{org}/nico/vpc/{id}')
        spec['paths']['/v2/org/{org}/nico/vpc/{vpcId}'] = item
        root, out, generated = self._run(tmp_path, spec)
        with open(os.path.join(out, 'resource_vpc.go')) as f:
            code = f.read()
        assert '"vpc_id"' not in code
        assert 'data.Id.ValueString()' in code

    def test_oneof_request_fields_included(self, tmp_path):
        """Request fields declared only inside oneOf branches must reach the
        schema and the request body (regression: the tenant-identity PUT
        sent an empty object).
        """
        spec = _spec()
        spec['paths']['/v2/org/{org}/nico/vpc']['post']['requestBody']['content']['application/json']['schema'] = {
            'oneOf': [
                _obj({'name': {'type': 'string'}, 'issuer': {'type': 'string'}}, required=['name']),
                _obj({'name': {'type': 'string'}, 'issuer': {'type': 'string'}, 'key': {'type': 'string'}},
                     required=['name', 'key']),
            ],
        }
        root, out, generated = self._run(tmp_path, spec)
        with open(os.path.join(out, 'resource_vpc.go')) as f:
            code = f.read()
        assert '"issuer": schema.StringAttribute{' in code
        assert '"key": schema.StringAttribute{' in code
        assert 'body["issuer"]' in code

    def test_writeonly_sensitive_across_occurrences(self, tmp_path):
        """writeOnly declared on any occurrence (e.g. only the update
        schema) marks the attribute Sensitive.
        """
        spec = _spec()
        # A neutral name in both schemas: only the cross-occurrence
        # writeOnly merge can mark it Sensitive, so removing that merge
        # fails this test (a secret-looking name would mask it).
        spec['paths']['/v2/org/{org}/nico/vpc']['post']['requestBody']['content']['application/json']['schema'] = _obj(
            {'name': {'type': 'string'}, 'bootstrap_channel': {'type': 'string'}}, required=['name'],
        )
        spec['paths']['/v2/org/{org}/nico/vpc/{id}']['patch'] = {
            'tags': ['VPC'],
            'requestBody': {'content': {'application/json': {'schema': _obj(
                {'name': {'type': 'string'}, 'bootstrap_channel': {'type': 'string', 'writeOnly': True}},
            )}}},
            'responses': {'200': {'content': {'application/json': {'schema': _obj(
                {'id': {'type': 'string'}, 'name': {'type': 'string'}},
            )}}}},
        }
        root, out, generated = self._run(tmp_path, spec)
        with open(os.path.join(out, 'resource_vpc.go')) as f:
            code = f.read()
        attrs = code.split('"bootstrap_channel": schema.StringAttribute{')[1].split('},')[0]
        assert 'Sensitive' in attrs

    def test_delete_query_params_sent(self, tmp_path):
        """Required delete query parameters become Optional attributes and
        are forwarded on destroy.
        """
        spec = _spec()
        spec['paths']['/v2/org/{org}/nico/vpc/{id}']['delete']['parameters'] = [
            {'name': 'siteId', 'in': 'query', 'required': True, 'schema': {'type': 'string'}},
            {'name': 'selector', 'in': 'query', 'required': True, 'schema': {'type': 'string'}},
        ]
        root, out, generated = self._run(tmp_path, spec)
        with open(os.path.join(out, 'resource_vpc.go')) as f:
            code = f.read()
        assert '"selector": schema.StringAttribute{' in code
        assert 'queryParams.Set("selector", data.Selector.ValueString())' in code
        assert 'r.client.Delete(ctx, apiPath, nil, queryParams)' in code
        assert '"strconv"' not in code

    def test_delete_query_params_keep_their_schema_type(self, tmp_path):
        """A boolean or numeric DELETE query is formatted from that type.

        Reusing a bool already declared on the update body, or synthesizing
        a DELETE-only number from its schema, must not call ValueString.
        """
        spec = _spec()
        spec['paths']['/v2/org/{org}/nico/vpc/{id}']['patch'] = {
            'tags': ['VPC'],
            'requestBody': {'content': {'application/json': {'schema': _obj({
                'name': {'type': 'string'},
                'acknowledgeFallbackImpact': {'type': 'boolean'},
            })}}},
            'responses': {'200': {'content': {'application/json': {'schema': _obj(
                {'id': {'type': 'string'}, 'name': {'type': 'string'}},
            )}}}},
        }
        spec['paths']['/v2/org/{org}/nico/vpc/{id}']['delete']['parameters'] = [
            {'name': 'acknowledgeFallbackImpact', 'in': 'query', 'schema': {'type': 'boolean'}},
            {'name': 'generation', 'in': 'query', 'schema': {'type': 'integer'}},
            {'name': 'weight', 'in': 'query', 'schema': {'type': 'number'}},
        ]
        root, out, generated = self._run(tmp_path, spec)
        with open(os.path.join(out, 'resource_vpc.go')) as f:
            code = f.read()
        assert '"strconv"' in code
        assert 'strconv.FormatBool(data.AcknowledgeFallbackImpact.ValueBool())' in code
        assert '"generation": schema.Int64Attribute{' in code
        assert 'strconv.FormatInt(data.Generation.ValueInt64(), 10)' in code
        assert '"weight": schema.Float64Attribute{' in code
        assert "strconv.FormatFloat(data.Weight.ValueFloat64(), 'f', -1, 64)" in code
        query_lines = [line for line in code.splitlines() if 'queryParams.Set(' in line]
        assert query_lines
        assert all('ValueString()' not in line for line in query_lines)

    def test_delete_query_id_uses_computed_id(self, tmp_path):
        spec = _spec()
        item = spec['paths'].pop('/v2/org/{org}/nico/vpc/{id}')
        spec['paths']['/v2/org/{org}/nico/vpc/{name}'] = item
        item['get']['responses']['200']['content']['application/json']['schema']['properties'].pop('id')
        item['delete']['parameters'] = [
            {'name': 'id', 'in': 'query', 'schema': {'type': 'string'}},
        ]
        _, out, _ = self._run(tmp_path, spec)
        with open(os.path.join(out, 'resource_vpc.go')) as f:
            code = f.read()
        assert 'queryParams.Set("id", data.Id.ValueString())' in code
        assert code.count('tfsdk:"id"') == 1
        assert '"strconv"' not in code

    def test_update_addresses_resource_from_prior_state(self, tmp_path):
        """Update resolves the path from prior state (the plan's computed id
        can be unknown) while the body comes from the plan.
        """
        spec = _spec()
        spec['paths']['/v2/org/{org}/nico/vpc/{id}']['patch'] = {
            'tags': ['VPC'],
            'requestBody': {'content': {'application/json': {'schema': _obj({'name': {'type': 'string'}})}}},
            'responses': {'200': {'content': {'application/json': {'schema': _obj(
                {'id': {'type': 'string'}, 'name': {'type': 'string'}},
            )}}}},
        }
        root, out, generated = self._run(tmp_path, spec)
        with open(os.path.join(out, 'resource_vpc.go')) as f:
            code = f.read()
        assert 'var state VpcResourceModel' in code
        assert 'req.State.Get(ctx, &state)...' in code
        assert 'state.Id.ValueString()' in code

    def test_no_resource_override_keeps_data_source(self, tmp_path):
        """A readable tag whose writes trigger one-shot operations stays a
        data source only.
        """
        spec = _spec()
        spec['paths']['/v2/org/{org}/nico/rotation'] = {
            'get': _resp(['Credential Rotation'], {'type': 'array', 'items': _obj({'id': {'type': 'string'}})}),
            'post': {
                'tags': ['Credential Rotation'],
                'requestBody': {'content': {'application/json': {'schema': _obj({})}}},
                'responses': {'202': {}},
            },
        }
        root, out, generated = self._run(tmp_path, spec)
        assert 'data_source_credential_rotation.go' in generated
        assert 'resource_credential_rotation.go' not in generated

    def test_singleton_put_updates_in_place(self, tmp_path):
        """A collection-scoped singleton created with PUT updates through
        the same PUT: fields must not look create-only, or any change plans
        a replacement the API does not require.
        """
        spec = _spec()
        spec['paths']['/v2/org/{org}/nico/site/{siteId}/config'] = {
            'put': {
                'tags': ['VPC'],
                'requestBody': {'content': {'application/json': {'schema': _obj(
                    {'issuer': {'type': 'string'}}, required=['issuer'],
                )}}},
                'responses': {'200': {'content': {'application/json': {'schema': _obj(
                    {'issuer': {'type': 'string'}},
                )}}}},
            },
            'get': _resp(['VPC'], _obj({'issuer': {'type': 'string'}})),
            'delete': {'tags': ['VPC'], 'responses': {'204': {}}},
        }
        root, out, generated = self._run(tmp_path, spec)
        assert 'resource_site_config.go' in generated
        with open(os.path.join(out, 'resource_site_config.go')) as f:
            code = f.read()
        assert 'func (r *SiteConfigResource) Update(' in code
        # Scoped to the Update body: Create also calls Put, so a whole-file
        # check cannot prove Update uses it.
        update_body = code.split('func (r *SiteConfigResource) Update(')[1].split('\nfunc ')[0]
        assert 'r.client.Put(ctx, apiPath, body)' in update_body
        # issuer is updatable through the PUT: no forced replacement.
        attrs = code.split('"issuer": schema.StringAttribute{')[1].split('},')[0]
        assert 'RequiresReplace' not in attrs

    def test_replace_fields_force_replacement(self, tmp_path):
        """Body fields that only select the owning scope (per-resource
        `replace_fields`) must plan a replacement even though the update
        body accepts them.
        """
        # task_rule carries replace_fields (its owning site) but no
        # scope_fields, so this isolates the replace_fields branch: vpc's
        # site_id would also force replacement through scope_fields.
        spec = _spec()
        spec['paths']['/v2/org/{org}/nico/task/rule/{id}'] = {
            'get': _resp(['Task Rule'], _obj({'id': {'type': 'string'}, 'name': {'type': 'string'}})),
            'patch': {
                'tags': ['Task Rule'],
                'requestBody': {'content': {'application/json': {'schema': _obj(
                    {'name': {'type': 'string'}, 'siteId': {'type': 'string'}},
                )}}},
                'responses': {'200': {'content': {'application/json': {'schema': _obj(
                    {'id': {'type': 'string'}, 'name': {'type': 'string'}},
                )}}}},
            },
            'delete': {'tags': ['Task Rule'], 'responses': {'204': {}}},
        }
        spec['paths']['/v2/org/{org}/nico/task/rule'] = {
            'get': _resp(['Task Rule'], {'type': 'array', 'items': _obj({'id': {'type': 'string'}})}),
            'post': {
                'tags': ['Task Rule'],
                'requestBody': {'content': {'application/json': {'schema': _obj(
                    {'name': {'type': 'string'}, 'siteId': {'type': 'string'}}, required=['name', 'siteId'],
                )}}},
                'responses': {'201': {'content': {'application/json': {'schema': _obj(
                    {'id': {'type': 'string'}},
                )}}}},
            },
        }
        root, out, generated = self._run(tmp_path, spec)
        with open(os.path.join(out, 'resource_task_rule.go')) as f:
            code = f.read()
        attrs = code.split('"site_id": schema.StringAttribute{')[1].split('},')[0]
        assert 'RequiresReplace' in attrs
        name_attrs = code.split('"name": schema.StringAttribute{')[1].split('},')[0]
        assert 'RequiresReplace' not in name_attrs

    def test_attestation_profile_site_id_forces_replacement(self, tmp_path):
        """An attestation profile's site_id selects the site client. Changing
        it must plan a replacement, while name stays an in-place update.
        """
        spec = _spec()
        spec['paths']['/v2/org/{org}/nico/attestation/profile/{id}'] = {
            'get': _resp(['Attestation'], _obj({'id': {'type': 'string'}, 'name': {'type': 'string'}})),
            'patch': {
                'tags': ['Attestation'],
                'requestBody': {'content': {'application/json': {'schema': _obj(
                    {'name': {'type': 'string'}, 'siteId': {'type': 'string'}},
                )}}},
                'responses': {'200': {'content': {'application/json': {'schema': _obj(
                    {'id': {'type': 'string'}, 'name': {'type': 'string'}},
                )}}}},
            },
            'delete': {'tags': ['Attestation'], 'responses': {'204': {}}},
        }
        spec['paths']['/v2/org/{org}/nico/attestation/profile'] = {
            'get': _resp(['Attestation'], {'type': 'array', 'items': _obj({'id': {'type': 'string'}})}),
            'post': {
                'tags': ['Attestation'],
                'requestBody': {'content': {'application/json': {'schema': _obj(
                    {'name': {'type': 'string'}, 'siteId': {'type': 'string'}}, required=['name', 'siteId'],
                )}}},
                'responses': {'201': {'content': {'application/json': {'schema': _obj(
                    {'id': {'type': 'string'}},
                )}}}},
            },
        }
        root, out, generated = self._run(tmp_path, spec)
        with open(os.path.join(out, 'resource_attestation_profile.go')) as f:
            code = f.read()
        attrs = code.split('"site_id": schema.StringAttribute{')[1].split('},')[0]
        assert 'RequiresReplace' in attrs
        name_attrs = code.split('"name": schema.StringAttribute{')[1].split('},')[0]
        assert 'RequiresReplace' not in name_attrs

    def test_import_id_validated_before_state_write(self, tmp_path):
        """A wrong-arity composite import ID must produce a diagnostic, not
        a panic on a missing component.
        """
        root, out, generated = self._run(tmp_path)
        with open(os.path.join(out, 'resource_vpc.go')) as f:
            code = f.read()
        assert 'Invalid import ID' in code
        assert 'len(parts) != 2' in code

    def test_read_without_item_get_lists_and_matches(self, tmp_path):
        """When the item route has no GET (DELETE-only), Read must refresh
        from the collection list and match the stored ID — a direct GET
        would 404 and make the resource look deleted.
        """
        spec = _spec()
        # Replace the vpc item GET with a DELETE-only route.
        del spec['paths']['/v2/org/{org}/nico/vpc/{id}']['get']
        root, out, generated = self._run(tmp_path, spec)
        with open(os.path.join(out, 'resource_vpc.go')) as f:
            code = f.read()
        assert 'r.client.List(ctx, apiPath, queryParams)' in code
        assert 'id == data.Id.ValueString()' in code

    def test_update_preserves_state_on_empty_response(self, tmp_path):
        """An update accepted with HTTP 204 (no body) must keep the prior ID
        and plan values instead of overwriting state with nulls.
        """
        spec = _spec()
        spec['paths']['/v2/org/{org}/nico/vpc/{id}']['patch'] = {
            'tags': ['VPC'],
            'requestBody': {'content': {'application/json': {'schema': _obj({'name': {'type': 'string'}})}}},
            'responses': {'204': {}},
        }
        root, out, generated = self._run(tmp_path, spec)
        with open(os.path.join(out, 'resource_vpc.go')) as f:
            code = f.read()
        assert 'if result != nil {' in code
        assert 'data.Id = state.Id' in code


class TestObjectResponseDataSources(TestGenerate):
    def _object_spec(self):
        """A collection GET returning a single object (like /tenant/current)."""
        spec = _spec()
        spec['paths']['/v2/org/{org}/nico/current-thing'] = {
            'get': _resp(['Current Thing'], _obj({'id': {'type': 'string'}, 'name': {'type': 'string'}})),
        }
        spec['tags'].append({'name': 'Current Thing', 'description': 'The current thing.'})
        return spec

    def test_object_get_reads_with_get_not_list(self, tmp_path):
        root, out, generated = self._run(tmp_path, self._object_spec())
        assert 'data_source_current_thing.go' in generated
        with open(os.path.join(out, 'data_source_current_thing.go')) as f:
            code = f.read()
        assert 'd.client.Get(ctx, apiPath, queryParams)' in code
        assert 'd.client.List(' not in code
        # No items attribute: the response is one object, not a list.
        assert '"items": schema.ListNestedAttribute{' not in code

    def test_list_data_source_still_lists(self, tmp_path):
        root, out, generated = self._run(tmp_path)
        with open(os.path.join(out, 'data_source_audit.go')) as f:
            code = f.read()
        assert 'd.client.List(' in code

    def test_scalar_array_collection_reads_scalars(self, tmp_path):
        """A collection GET returning a scalar array (label-key discovery)
        exposes a typed list attribute and reads with the scalar client —
        the paginated object list cannot decode it.
        """
        spec = _spec()
        spec['tags'].append({'name': 'Label Key', 'description': 'Well-known label keys.'})
        spec['paths']['/v2/org/{org}/nico/label-key'] = {
            'get': _resp(['Label Key'], {'type': 'array', 'items': {'type': 'string'}}),
        }
        root, out, generated = self._run(tmp_path, spec)
        assert 'data_source_label_key.go' in generated
        with open(os.path.join(out, 'data_source_label_key.go')) as f:
            code = f.read()
        assert 'd.client.ListScalars(ctx, apiPath, queryParams)' in code
        assert 'types.ListValueFrom(ctx, types.StringType, vals)' in code
        assert '"items": schema.ListAttribute{' in code
        assert 'ListNestedAttribute' not in code

    def test_ref_object_response_detected(self, tmp_path):
        """An object-valued collection GET declared through a $ref (like
        /tenant/current) must be classified as an object read — the
        unresolved $ref carries no type, so the naive check misfiles it as
        a list.
        """
        spec = _spec()
        spec['components'] = {'schemas': {
            'CurrentThing': _obj({'id': {'type': 'string'}, 'name': {'type': 'string'}}),
        }}
        spec['paths']['/v2/org/{org}/nico/current-thing'] = {
            'get': {
                'tags': ['Current Thing'],
                'responses': {'200': {'content': {'application/json': {'schema': {
                    '$ref': '#/components/schemas/CurrentThing',
                }}}}},
            },
        }
        spec['tags'].append({'name': 'Current Thing', 'description': 'The current thing.'})
        root, out, generated = self._run(tmp_path, spec)
        with open(os.path.join(out, 'data_source_current_thing.go')) as f:
            code = f.read()
        assert 'd.client.Get(ctx, apiPath, queryParams)' in code
        assert 'd.client.List(' not in code
        # Fields come from the referenced schema.
        assert 'data.Name = StringFromAPI(result["name"])' in code


class TestSkipPathsCurrentSpec:
    def test_skip_paths_exist_in_spec(self):
        """Every configured skip path must match a real spec path.

        The API namespace moved from ``carbide`` to ``nico`` after the first
        Terraform backend was written, silently turning every skip into a
        no-op; this pins the list to the current spec so a future rename or
        removal fails here instead of leaking endpoints into the provider.
        """
        spec = load_spec(_spec_path())
        paths = set(spec['paths'])
        stale = sorted(p for p in SKIP_PATHS if p not in paths)
        assert stale == []


def _spec_path():
    return os.path.join(
        os.path.dirname(os.path.abspath(__file__)), '..', '..', '..',
        'rest-api', 'openapi', 'spec.yaml',
    )


def _expected_surface_names(spec):
    """Derive the expected provider surface from the raw spec, independently
    of the generator's grouping and CRUD analysis.

    For every non-skipped path operation, resolve its resource name from the
    tag (and nested-path key) and collect the names, together with whether
    the tag has any GET. Write-only tags are imperative actions, not
    Terraform surfaces (Read cannot refresh them), so they must produce no
    file. The generator must produce at least one file per readable name,
    and no file for anything else.
    """
    methods_by_name = {}
    for path, path_item in spec['paths'].items():
        if path in SKIP_PATHS:
            continue
        for method in ('get', 'post', 'patch', 'put', 'delete'):
            operation = path_item.get(method)
            if not operation:
                continue
            tags = operation.get('tags', [])
            if not tags or tags[0] in SKIP_TAGS:
                continue
            tag = PATH_TAG_OVERRIDES.get(path, tags[0])
            name = TAG_TO_RESOURCE.get(tag, camel_to_snake(tag.replace(' ', '')))
            nested = detect_nested_resource_key(path)
            if nested and nested != name:
                name = nested
            methods_by_name.setdefault(name, set()).add(method.upper())
    return {name for name, methods in methods_by_name.items() if 'GET' in methods}


class TestFullSpecCoverage:
    def test_attestation_job_list_reads_cursor_page(self, tmp_path):
        generate(load_spec(_spec_path()), str(tmp_path))
        code = (tmp_path / 'data_source_attestation_job.go').read_text()
        item_read, list_read = code.split('func (d *AttestationJobDataSource) Read(')[1].split('} else if true {')
        assert 'd.client.ResolvePath("/v2/org/{org}/nico/attestation/job/{jobId}"' in item_read
        assert 'd.client.ResolvePath("/v2/org/{org}/nico/attestation/job"' in list_read
        assert 'd.client.Get(ctx, apiPath, queryParams)' in list_read
        assert 'd.client.List(' not in list_read
        assert 'queryParams.Set("pageToken", data.PageToken.ValueString())' in list_read
        assert 'queryParams.Set("pageToken"' not in item_read
        assert 'result["jobs"]' in list_read
        assert 'StringFromAPI(m_items["attestationStatus"])' in list_read
        assert 'data.NextPageToken = StringFromAPI(result["nextPageToken"])' in list_read

    def test_generated_files_cover_the_spec(self, tmp_path):
        """Every spec entry the policy admits must yield a provider file.

        This is the accuracy gate for the Terraform backend: nothing
        generated is committed, so nothing can go stale — the failure mode
        to guard against is the generator (or its skip policy) silently
        failing to cover the spec, which no regenerate-and-compare check
        can see because both sides come from the same generator.
        """
        spec = load_spec(_spec_path())
        out = str(tmp_path / 'provider')
        generated = generate(spec, out)

        expected = _expected_surface_names(spec)
        got_resources, got_sources = set(), set()
        for g in generated:
            if g == 'resources_registry.go':
                continue
            assert g.startswith(('resource_', 'data_source_')), g
            if g.startswith('resource_'):
                got_resources.add(g[len('resource_'):-3])
            else:
                got_sources.add(g[len('data_source_'):-3])

        # Compare by kind: dropping data_source_instance.go while keeping
        # resource_instance.go must fail, not pass on the shared name.
        missing = sorted(expected - (got_resources | got_sources))
        leaked = sorted((got_resources | got_sources) - expected)
        missing_sources = sorted(expected - got_sources)
        assert missing == [], 'spec entries with no generated file: %s' % missing
        assert leaked == [], 'generated files with no spec entry: %s' % leaked
        assert missing_sources == [], 'readable spec entries with no data source: %s' % missing_sources

    def test_generation_is_deterministic(self, tmp_path):
        """Two generation runs must produce byte-identical output.

        The publish workflow syncs what CI validated; any nondeterminism
        (ordering, timestamps) would make that comparison meaningless.
        """
        spec = load_spec(_spec_path())
        out1 = str(tmp_path / 'run1')
        out2 = str(tmp_path / 'run2')
        files1 = generate(spec, out1)
        files2 = generate(spec, out2)
        assert files1 == files2
        for name in files1:
            with open(os.path.join(out1, name)) as f1, open(os.path.join(out2, name)) as f2:
                assert f1.read() == f2.read(), name

    def test_emitted_read_matches_the_spec_read_route(self, tmp_path):
        """Every generated resource's Read must use a route the API serves:
        an item GET (or object-valued collection GET) reads with Get; a
        DELETE-only item route (measured-boot approvals) must refresh from
        the collection list and match the stored identifier — the field the
        API actually returns, which is not always `id`.

        Checks the emitted code, so a generator regression that reverts a
        read to an unserved route fails here.
        """
        spec = load_spec(_spec_path())
        out = str(tmp_path / 'provider')
        generate(spec, out)
        groups = group_paths_by_tag(spec, SKIP_PATHS, SKIP_TAGS, tag_to_resource_name)
        for tag, group in groups.items():
            ri = analyze_resource(tag, group, spec)
            writable = ri['has_create'] or ri['has_update'] or ri['has_delete']
            readable = ri['has_list'] or ri['has_get']
            # The force_resource override wins over the read-only parent
            # tag (Rack/Tray health reports), so their generated Read
            # methods are checked too.
            force_resource = RESOURCE_OVERRIDES.get(ri['module_name'], {}).get('force_resource', False)
            if not (writable and readable) or (tag in READ_ONLY_TAGS and not force_resource):
                continue
            if RESOURCE_OVERRIDES.get(ri['module_name'], {}).get('no_resource'):
                continue
            path = os.path.join(out, 'resource_%s.go' % ri['module_name'])
            with open(path) as f:
                code = f.read()
            kind = classify_read(ri)
            assert kind is not None, ri['module_name']
            # Scope the assertions to the Read method itself: a matching
            # URL in Delete must not satisfy the read-route check.
            pascal = ''.join(w.capitalize() for w in ri['module_name'].split('_'))
            read_sig = 'func (r *%sResource) Read(' % pascal
            assert read_sig in code, ri['module_name']
            read_body = code.split(read_sig)[1].split('\nfunc ')[0]
            if kind in ('item', 'object'):
                assert 'r.client.Get(ctx, apiPath, queryParams)' in read_body, ri['module_name']
                # The verb alone is not enough: the URL must be the route
                # the spec serves for this read (item route for 'item',
                # collection route for 'object').
                route = ri['item_path'] if kind == 'item' else ri['collection_path']
                assert 'r.client.ResolvePath("%s"' % route in read_body, ri['module_name']
            else:
                # List-backed: match on the identity field the response
                # actually declares (id, or the item placeholder such as
                # the health-report `source`).
                response_props = (ri.get('response_schema') or {}).get('properties', {})
                identity = RESOURCE_OVERRIDES.get(ri['module_name'], {}).get('identity_field') or (
                    'id' if 'id' in response_props else (ri.get('id_param') or 'id'))
                assert 'r.client.List(ctx, apiPath, queryParams)' in read_body, ri['module_name']
                assert 'item["%s"].(string)' % identity in read_body, ri['module_name']
                assert 'r.client.ResolvePath("%s"' % (ri['collection_path'] or ri['item_path']) in read_body, ri['module_name']
