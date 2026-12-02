# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""Terraform provider Go file generator backend.

Generates resource_*.go, data_source_*.go, and resources_registry.go for the
Terraform provider from the NICo OpenAPI spec.

The generated Go files are uncommitted build artifacts under
``contrib/terraform/internal/provider/`` (validated in CI and regenerated at
release time by ``terraform-publish.yml``, which syncs them to the Registry's
dedicated ``terraform-provider-nvidia-infra-controller`` repository). Nothing
generated is committed, so nothing can go stale; accuracy is enforced by the
spec-coverage unit test and by building the generated code in CI.
"""

import glob
import json
import os
import re
import sys

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from common import (
    camel_to_snake,
    classify_read,
    route_query_names,
    is_secret_field as _is_secret_field,
    resolve_ref,
    resolve_refs_recursive,
    resolve_composition,
    classify_path,
    extract_id_param,
    group_paths_by_tag,
    analyze_resource,
)
from backends.terraform_config import (
    RESOURCE_OVERRIDES,
    READ_ONLY_TAGS,
    SKIP_TAGS,
    TAG_TO_RESOURCE,
    SKIP_PATHS,
)

_PATH_PARAM_RE = re.compile(r'\{(\w+)\}')

# terraform-plugin-framework expresses RequiresReplace as a typed plan
# modifier, not a schema field: tf_attr_type -> (Go modifier type, package).
_PLAN_MODIFIER = {
    'string': ('String', 'stringplanmodifier'),
    'int64': ('Int64', 'int64planmodifier'),
    'bool': ('Bool', 'boolplanmodifier'),
    'float64': ('Float64', 'float64planmodifier'),
    'map_string': ('Map', 'mapplanmodifier'),
    'list_string': ('List', 'listplanmodifier'),
    'list_int64': ('List', 'listplanmodifier'),
    'list_bool': ('List', 'listplanmodifier'),
    'list_nested': ('List', 'listplanmodifier'),
    'single_nested': ('Object', 'objectplanmodifier'),
}

_RESERVED_TF_NAMES = frozenset({
    'count', 'depends_on', 'for_each', 'lifecycle',
    'provider', 'provisioner', 'connection',
})


# ---------------------------------------------------------------------------
# Name helpers
# ---------------------------------------------------------------------------

def snake_to_pascal(name):
    return ''.join(word.capitalize() for word in name.split('_'))


def tag_to_resource_name(tag):
    if tag in TAG_TO_RESOURCE:
        return TAG_TO_RESOURCE[tag]
    return camel_to_snake(tag.replace(' ', ''))


def safe_tf_name(name):
    return (name + '_value') if name in _RESERVED_TF_NAMES else name


def get_schema_type(schema):
    t = schema.get('type', 'string')
    if isinstance(t, list):
        non_null = [x for x in t if x != 'null']
        return non_null[0] if non_null else 'string'
    return t


def safe_format(template, **kwargs):
    """Substitute {key} placeholders without interpreting Go-style {} braces.

    The template's ``{{``/``}}`` escapes are resolved before substitution so
    that Go code in the substituted values passes through verbatim — nested
    closing braces like ``AttrTypes()}}`` in generated type expressions must
    survive intact.
    """
    result = template.replace('{{', '\x00').replace('}}', '\x01')
    for k in sorted(kwargs.keys(), key=lambda x: -len(x)):
        result = result.replace('{' + k + '}', str(kwargs[k]))
    return result.replace('\x00', '{').replace('\x01', '}')


def go_str(s):
    """Escape a string for use inside a Go interpreted string literal.

    json.dumps produces a valid JSON string; its content is also a valid Go
    interpreted string, so stripping the outer quotes gives us a correctly
    escaped Go string body (backslashes, quotes, control characters).
    """
    return json.dumps(' '.join(s.split()), ensure_ascii=False)[1:-1]


# ---------------------------------------------------------------------------
# Field analysis
# ---------------------------------------------------------------------------

def analyze_field(prop_name, prop_schema, spec, resource_pascal, required_fields):
    snake_name = safe_tf_name(camel_to_snake(prop_name))
    pascal_name = snake_to_pascal(snake_name)
    schema_type = get_schema_type(prop_schema)
    description = go_str(prop_schema.get('description', '%s attribute.' % snake_name))

    base = {
        'snake_name': snake_name,
        'pascal_name': pascal_name,
        'json_name': prop_name,
        'required': prop_name in required_fields,
        'read_only': prop_schema.get('readOnly', False),
        # writeOnly fields are credentials; the provider must mark them
        # Sensitive so plans do not echo them in clear text. Names matching
        # the shared credential heuristic (mirrored from the Ansible
        # backend's _is_secret_field) are also masked, for fields the spec
        # does not mark.
        'sensitive': prop_schema.get('writeOnly', False) or _is_secret_field(snake_name),
        'description': description,
        'enum': prop_schema.get('enum'),
        'sub_fields': [],
        'nested_type_name': None,
        'element_go_type': None,
        'tf_attr_type': None,
        'go_type': None,
    }

    if schema_type == 'string':
        base.update({'go_type': 'types.String', 'tf_attr_type': 'string'})
    elif schema_type == 'integer':
        base.update({'go_type': 'types.Int64', 'tf_attr_type': 'int64'})
    elif schema_type == 'boolean':
        base.update({'go_type': 'types.Bool', 'tf_attr_type': 'bool'})
    elif schema_type == 'number':
        base.update({'go_type': 'types.Float64', 'tf_attr_type': 'float64'})
    elif schema_type == 'object' and 'additionalProperties' in prop_schema:
        base.update({'go_type': 'types.Map', 'tf_attr_type': 'map_string'})
    elif schema_type == 'object' and 'properties' in prop_schema:
        nested_name = resource_pascal + pascal_name
        sub_fields = analyze_schema_fields(prop_schema, spec, nested_name)
        base.update({
            'go_type': 'types.Object',
            'tf_attr_type': 'single_nested',
            'nested_type_name': nested_name,
            'sub_fields': sub_fields,
        })
    elif schema_type == 'array':
        items_schema = prop_schema.get('items', {})
        if '$ref' in items_schema:
            items_schema = resolve_refs_recursive(spec, items_schema)
        items_type = get_schema_type(items_schema)

        if items_type == 'string':
            base.update({'go_type': 'types.List', 'tf_attr_type': 'list_string', 'element_go_type': 'types.StringType'})
        elif items_type == 'integer':
            base.update({'go_type': 'types.List', 'tf_attr_type': 'list_int64', 'element_go_type': 'types.Int64Type'})
        elif items_type == 'boolean':
            base.update({'go_type': 'types.List', 'tf_attr_type': 'list_bool', 'element_go_type': 'types.BoolType'})
        elif items_type in ('object',) or 'properties' in items_schema:
            nested_name = resource_pascal + pascal_name + 'Item'
            sub_fields = analyze_schema_fields(items_schema, spec, nested_name)
            base.update({
                'go_type': 'types.List',
                'tf_attr_type': 'list_nested',
                'nested_type_name': nested_name,
                'sub_fields': sub_fields,
            })
        else:
            base.update({'go_type': 'types.List', 'tf_attr_type': 'list_string', 'element_go_type': 'types.StringType'})
    else:
        base.update({'go_type': 'types.String', 'tf_attr_type': 'string'})

    return base


def analyze_schema_fields(schema, spec, resource_pascal):
    if not schema or 'properties' not in schema:
        return []
    required_fields = schema.get('required', [])
    return [
        analyze_field(prop_name, prop_schema, spec, resource_pascal, required_fields)
        for prop_name, prop_schema in schema.get('properties', {}).items()
    ]


def merge_resource_fields(resource_info, spec):
    resource_name = resource_info['resource_name']
    resource_pascal = snake_to_pascal(resource_name)
    field_map = {}

    def add_fields(schema, flag):
        if not schema:
            return
        # Flatten oneOf/allOf request bodies (e.g. the tenant-identity PUT,
        # whose branches carry issuer/defaultAudience/tokenTtlSeconds)
        # without them the merged schema has no top-level properties and
        # every request field would be dropped.
        if 'oneOf' in schema or 'allOf' in schema:
            schema = resolve_composition(schema, spec) or schema
        if 'properties' not in schema:
            return
        required_fields = schema.get('required', [])
        for prop_name, prop_schema in schema.get('properties', {}).items():
            snake_name = camel_to_snake(prop_name)
            if snake_name not in field_map:
                f = analyze_field(prop_name, prop_schema, spec, resource_pascal, required_fields)
                f['in_create'] = False
                f['in_update'] = False
                f['in_response'] = False
                field_map[snake_name] = f
            field_map[snake_name][flag] = True
            # writeOnly can be declared on any occurrence (e.g. only on the
            # update schema); once any occurrence marks the field, it stays
            # sensitive.
            if prop_schema.get('writeOnly'):
                field_map[snake_name]['sensitive'] = True
            if flag == 'in_create' and prop_name in required_fields:
                field_map[snake_name]['required'] = True

    add_fields(resource_info.get('create_schema'), 'in_create')
    add_fields(resource_info.get('update_schema'), 'in_update')
    add_fields(resource_info.get('response_schema'), 'in_response')

    # Scope parameters come from the path, excluding the resource's own ID
    # placeholder (substituted from the computed `id`, never configured)
    # and the org. The ID placeholder must not become a required input:
    # the documented configuration does not set it.
    id_snake = safe_tf_name(camel_to_snake(resource_info.get('id_param') or 'id'))
    path_params = set()
    for path in (resource_info.get('collection_path') or '', resource_info.get('item_path') or ''):
        for match in _PATH_PARAM_RE.findall(path):
            if match != 'org' and safe_tf_name(camel_to_snake(match)) != id_snake:
                path_params.add(safe_tf_name(camel_to_snake(match)))

    return list(field_map.values()), path_params


# ---------------------------------------------------------------------------
# Go code generation helpers
# ---------------------------------------------------------------------------

def go_struct_field(field):
    return '\t%s %s `tfsdk:"%s"`' % (field['pascal_name'], field['go_type'], field['snake_name'])


def _tf_attr_type_expr(f):
    """Return the Go attr.Type expression for a field."""
    t = f['tf_attr_type']
    if t == 'string':
        return 'types.StringType'
    elif t == 'int64':
        return 'types.Int64Type'
    elif t == 'bool':
        return 'types.BoolType'
    elif t == 'float64':
        return 'types.Float64Type'
    elif t == 'map_string':
        return 'types.MapType{ElemType: types.StringType}'
    elif t in ('list_string', 'list_int64', 'list_bool'):
        return 'types.ListType{ElemType: %s}' % (f['element_go_type'] or 'types.StringType')
    elif t == 'single_nested':
        return 'types.ObjectType{AttrTypes: %sAttrTypes()}' % f['nested_type_name']
    elif t == 'list_nested':
        return 'types.ListType{ElemType: types.ObjectType{AttrTypes: %sAttrTypes()}}' % f['nested_type_name']
    return 'types.StringType'


def go_nested_structs(fields, depth=0):
    """Emit AttrTypes() functions for nested object/list types."""
    lines = []
    for f in fields:
        if f['tf_attr_type'] in ('list_nested', 'single_nested') and f['sub_fields']:
            type_name = f['nested_type_name']
            lines.append('func %sAttrTypes() map[string]attr.Type {' % type_name)
            lines.append('\treturn map[string]attr.Type{')
            for sf in f['sub_fields']:
                lines.append('\t\t"%s": %s,' % (sf['snake_name'], _tf_attr_type_expr(sf)))
            lines.append('\t}')
            lines.append('}')
            lines.append('')
            lines.extend(go_nested_structs(f['sub_fields'], depth + 1))
    return lines


def go_schema_attribute(field, required=False, optional=False, computed=False, requires_replace=False):
    desc = go_str(field['description'])
    req_str = 'true' if required else 'false'
    opt_str = 'true' if optional else 'false'
    comp_str = 'true' if computed else 'false'
    # RequiresReplace is expressed as a typed plan modifier and exists only
    # on resource/schema attributes, so it is emitted only when explicitly
    # requested (never for data sources or nested attributes).
    pm = _PLAN_MODIFIER.get(field['tf_attr_type']) if requires_replace else None
    repl_lines = (['\tPlanModifiers: []planmodifier.%s{' % pm[0],
                   '\t\t%s.RequiresReplace(),' % pm[1],
                   '\t},'] if pm else [])
    # writeOnly fields are credentials; Sensitive keeps them out of plans.
    sens_lines = ['\tSensitive:      true,'] if field.get('sensitive') else []
    t = field['tf_attr_type']

    if t in ('string', 'int64', 'bool', 'float64'):
        attr_type = {'string': 'schema.StringAttribute', 'int64': 'schema.Int64Attribute',
                     'bool': 'schema.BoolAttribute', 'float64': 'schema.Float64Attribute'}[t]
        return ['"%s": %s{' % (field['snake_name'], attr_type),
                '\tRequired:       %s,' % req_str, '\tOptional:       %s,' % opt_str,
                '\tComputed:       %s,' % comp_str, *repl_lines, *sens_lines,
                '\tDescription:    "%s",' % desc, '},']
    elif t == 'map_string':
        return ['"%s": schema.MapAttribute{' % field['snake_name'],
                '\tElementType:    types.StringType,',
                '\tRequired:       %s,' % req_str, '\tOptional:       %s,' % opt_str,
                '\tComputed:       %s,' % comp_str, *repl_lines, *sens_lines,
                '\tDescription:    "%s",' % desc, '},']
    elif t in ('list_string', 'list_int64', 'list_bool'):
        elem_type = field['element_go_type'] or 'types.StringType'
        return ['"%s": schema.ListAttribute{' % field['snake_name'],
                '\tElementType:    %s,' % elem_type,
                '\tRequired:       %s,' % req_str, '\tOptional:       %s,' % opt_str,
                '\tComputed:       %s,' % comp_str, *repl_lines, *sens_lines,
                '\tDescription:    "%s",' % desc, '},']
    elif t == 'list_nested':
        nested_attrs = go_schema_attrs_block(field['sub_fields'], computed_only=computed)
        lines = ['"%s": schema.ListNestedAttribute{' % field['snake_name'],
                 '\tRequired:       %s,' % req_str, '\tOptional:       %s,' % opt_str,
                 '\tComputed:       %s,' % comp_str, *repl_lines,
                 '\tDescription:    "%s",' % desc,
                 '\tNestedObject:   schema.NestedAttributeObject{',
                 '\t\tAttributes: map[string]schema.Attribute{']
        for line in nested_attrs:
            lines.append('\t\t\t' + line)
        lines += ['\t\t},', '\t},', '},']
        return lines
    elif t == 'single_nested':
        nested_attrs = go_schema_attrs_block(field['sub_fields'], computed_only=computed)
        lines = ['"%s": schema.SingleNestedAttribute{' % field['snake_name'],
                 '\tRequired:       %s,' % req_str, '\tOptional:       %s,' % opt_str,
                 '\tComputed:       %s,' % comp_str, *repl_lines,
                 '\tDescription:    "%s",' % desc,
                 '\tAttributes: map[string]schema.Attribute{']
        for line in nested_attrs:
            lines.append('\t\t' + line)
        lines += ['\t},', '},']
        return lines
    return ['"%s": schema.StringAttribute{Optional: true, Computed: true, Description: "%s"},' % (field['snake_name'], desc)]


def go_schema_attrs_block(fields, computed_only=False):
    lines = []
    for f in fields:
        if f['read_only'] or computed_only:
            lines.extend(go_schema_attribute(f, required=False, optional=False, computed=True))
        elif f['required']:
            lines.extend(go_schema_attribute(f, required=True, optional=False, computed=False))
        else:
            lines.extend(go_schema_attribute(f, required=False, optional=True, computed=True))
    return lines


def go_populate_model_field(field, source_var='result'):
    t = field['tf_attr_type']
    sn = field['snake_name']
    pn = field['pascal_name']
    jn = field['json_name']

    if t == 'string':
        return ['data.%s = StringFromAPI(%s["%s"])' % (pn, source_var, jn)]
    elif t == 'int64':
        return ['data.%s = Int64FromAPI(%s["%s"])' % (pn, source_var, jn)]
    elif t == 'bool':
        return ['data.%s = BoolFromAPI(%s["%s"])' % (pn, source_var, jn)]
    elif t == 'float64':
        return ['data.%s = Float64FromAPI(%s["%s"])' % (pn, source_var, jn)]
    elif t == 'map_string':
        return [
            'if rawMap_%s := StringMapFromAPI(%s["%s"]); rawMap_%s != nil {' % (sn, source_var, jn, sn),
            '\tmv, d := types.MapValueFrom(ctx, types.StringType, rawMap_%s)' % sn,
            '\tdiags.Append(d...)',
            '\tdata.%s = mv' % pn,
            '} else {',
            '\tdata.%s = types.MapNull(types.StringType)' % pn,
            '}',
        ]
    elif t in ('list_string', 'list_int64', 'list_bool'):
        elem_type = field['element_go_type'] or 'types.StringType'
        slice_helper = {'list_string': 'StringSliceFromAPI', 'list_int64': 'Int64SliceFromAPI', 'list_bool': 'BoolSliceFromAPI'}[t]
        return [
            'if rawSlice_%s := %s(%s["%s"]); rawSlice_%s != nil {' % (sn, slice_helper, source_var, jn, sn),
            '\tlv, d := types.ListValueFrom(ctx, %s, rawSlice_%s)' % (elem_type, sn),
            '\tdiags.Append(d...)',
            '\tdata.%s = lv' % pn,
            '} else {',
            '\tdata.%s = types.ListNull(%s)' % (pn, elem_type),
            '}',
        ]
    elif t == 'list_nested':
        nested_type = field['nested_type_name']
        sub_fields = field['sub_fields']
        lines = [
            'if rawItems_%s, ok := %s["%s"].([]interface{}); ok && rawItems_%s != nil {' % (sn, source_var, jn, sn),
            '\tvar items_%s []map[string]interface{}' % sn,
            '\tfor _, raw_%s := range rawItems_%s {' % (sn, sn),
            '\t\tm_%s, _ := raw_%s.(map[string]interface{})' % (sn, sn),
            '\t\tif m_%s == nil { m_%s = map[string]interface{}{} }' % (sn, sn),
            '\t\titems_%s = append(items_%s, m_%s)' % (sn, sn, sn),
            '\t}',
            '\tlv_%s, d_%s := types.ListValueFrom(ctx, types.ObjectType{AttrTypes: %sAttrTypes()}, items_%s)' % (sn, sn, nested_type, sn),
            '\tdiags.Append(d_%s...)' % sn,
            '\tdata.%s = lv_%s' % (pn, sn),
            '} else {',
            '\tdata.%s = types.ListNull(types.ObjectType{AttrTypes: %sAttrTypes()})' % (pn, nested_type),
            '}',
        ]
        return lines
    elif t == 'single_nested':
        nested_type = field['nested_type_name']
        lines = [
            'if rawObj_%s, ok := %s["%s"].(map[string]interface{}); ok {' % (sn, source_var, jn),
            '\tov_%s, d_%s := types.ObjectValueFrom(ctx, %sAttrTypes(), rawObj_%s)' % (sn, sn, nested_type, sn),
            '\tdiags.Append(d_%s...)' % sn,
            '\tdata.%s = ov_%s' % (pn, sn),
            '} else {',
            '\tdata.%s = types.ObjectNull(%sAttrTypes())' % (pn, nested_type),
            '}',
        ]
        return lines
    return []


def go_populate_nested_field(field, source_var, dest_var):
    t = field['tf_attr_type']
    pn = field['pascal_name']
    jn = field['json_name']
    if t == 'string':
        return ['%s.%s = StringFromAPI(%s["%s"])' % (dest_var, pn, source_var, jn)]
    elif t == 'int64':
        return ['%s.%s = Int64FromAPI(%s["%s"])' % (dest_var, pn, source_var, jn)]
    elif t == 'bool':
        return ['%s.%s = BoolFromAPI(%s["%s"])' % (dest_var, pn, source_var, jn)]
    elif t == 'float64':
        return ['%s.%s = Float64FromAPI(%s["%s"])' % (dest_var, pn, source_var, jn)]
    return ['// %s: complex nested field — expand manually if needed' % jn]


def go_build_body_field(field):
    t = field['tf_attr_type']
    sn = field['snake_name']
    pn = field['pascal_name']
    jn = field['json_name']

    if t in ('string', 'int64', 'bool', 'float64'):
        val_method = {'string': 'ValueString', 'int64': 'ValueInt64', 'bool': 'ValueBool', 'float64': 'ValueFloat64'}[t]
        return ['if !data.%s.IsNull() && !data.%s.IsUnknown() {' % (pn, pn),
                '\tbody["%s"] = data.%s.%s()' % (jn, pn, val_method), '}']
    elif t == 'map_string':
        return ['if !data.%s.IsNull() && !data.%s.IsUnknown() {' % (pn, pn),
                '\tvar m_%s map[string]string' % sn,
                '\tdata.%s.ElementsAs(ctx, &m_%s, false)' % (pn, sn),
                '\tbody["%s"] = m_%s' % (jn, sn), '}']
    elif t in ('list_string', 'list_int64', 'list_bool'):
        go_elem = {'list_string': 'string', 'list_int64': 'int64', 'list_bool': 'bool'}[t]
        return ['if !data.%s.IsNull() && !data.%s.IsUnknown() {' % (pn, pn),
                '\tvar sl_%s []%s' % (sn, go_elem),
                '\tdata.%s.ElementsAs(ctx, &sl_%s, false)' % (pn, sn),
                '\tbody["%s"] = sl_%s' % (jn, sn), '}']
    elif t == 'list_nested':
        nested_type = field['nested_type_name']
        return ['if !data.%s.IsNull() && !data.%s.IsUnknown() {' % (pn, pn),
                '\tvar items_%s []map[string]interface{}' % sn,
                '\tdata.%s.ElementsAs(ctx, &items_%s, false)' % (pn, sn),
                '\tbody["%s"] = items_%s' % (jn, sn), '}']
    elif t == 'single_nested':
        nested_type = field['nested_type_name']
        return ['if !data.%s.IsNull() && !data.%s.IsUnknown() {' % (pn, pn),
                '\tvar obj_%s map[string]interface{}' % sn,
                '\tdata.%s.As(ctx, &obj_%s, basetypes.ObjectAsOptions{})' % (pn, sn),
                '\tbody["%s"] = obj_%s' % (jn, sn), '}']
    return []


def go_build_nested_body_field(field, source_var, dest_map):
    t = field['tf_attr_type']
    pn = field['pascal_name']
    jn = field['json_name']
    if t == 'string':
        return ['if !%s.%s.IsNull() { %s["%s"] = %s.%s.ValueString() }' % (source_var, pn, dest_map, jn, source_var, pn)]
    elif t == 'int64':
        return ['if !%s.%s.IsNull() { %s["%s"] = %s.%s.ValueInt64() }' % (source_var, pn, dest_map, jn, source_var, pn)]
    elif t == 'bool':
        return ['if !%s.%s.IsNull() { %s["%s"] = %s.%s.ValueBool() }' % (source_var, pn, dest_map, jn, source_var, pn)]
    elif t == 'float64':
        return ['if !%s.%s.IsNull() { %s["%s"] = %s.%s.ValueFloat64() }' % (source_var, pn, dest_map, jn, source_var, pn)]
    return ['// %s: complex nested field — expand manually if needed' % jn]


def go_path_params(item_path, resource_info, source_var='data'):
    """Path parameter map literal. ``source_var`` selects the model the
    values are read from: plan data for Create, prior state for Update
    (where the plan's computed id can still be unknown)."""
    id_param = resource_info.get('id_param') or 'id'
    params = []
    if item_path:
        for match in _PATH_PARAM_RE.findall(item_path):
            if match == 'org':
                continue
            snake_param = safe_tf_name(camel_to_snake(match))
            if snake_param == safe_tf_name(camel_to_snake(id_param)):
                params.append('"%s": %s.Id.ValueString()' % (match, source_var))
            else:
                params.append('"%s": %s.%s.ValueString()' % (match, source_var, snake_to_pascal(snake_param)))
    return 'map[string]string{%s}' % ', '.join(params) if params else 'map[string]string{}'


# ---------------------------------------------------------------------------
# Resource file generation
# ---------------------------------------------------------------------------

def generate_resource_file(resource_info, spec, overrides):
    resource_name = resource_info['resource_name']
    resource_pascal = snake_to_pascal(resource_name)
    tag = resource_info['tag']
    description = go_str(resource_info.get('description') or 'Manages %s resources.' % tag)

    item_path_early = resource_info.get('item_path') or ''
    # Collection-scoped singletons created with PUT (e.g. a site's
    # tenant-identity config) update through the same PUT: the API keeps
    # the object and, without this, every field looks create-only and any
    # change plans a replacement the API does not require. Must run before
    # field merging so the PUT fields are marked updatable.
    update_schema = resource_info.get('update_schema')
    if not item_path_early and not resource_info.get('has_update') \
            and resource_info.get('has_create') and resource_info.get('create_method') == 'PUT':
        update_schema = resource_info.get('create_schema')
        resource_info = dict(resource_info, has_update=True, update_schema=update_schema, update_method='PUT')

    fields, path_params = merge_resource_fields(resource_info, spec)
    scope_fields = overrides.get('scope_fields', [])
    # Body fields that only select the owning scope (the API accepts them in
    # an update body but never moves the object): changing one must plan a
    # replacement, not an in-place update the API silently ignores.
    replace_fields = set(overrides.get('replace_fields', []))
    for sf in scope_fields:
        path_params.add(sf)

    def _composed(schema):
        if schema and ('oneOf' in schema or 'allOf' in schema):
            return resolve_composition(schema, spec) or schema
        return schema or {}

    create_field_names = set(
        camel_to_snake(p) for p in _composed(resource_info.get('create_schema')).get('properties', {})
    )
    update_field_names = set(
        camel_to_snake(p) for p in _composed(update_schema).get('properties', {})
    )

    collection_path = resource_info.get('collection_path') or ''
    item_path = resource_info.get('item_path') or ''
    # Collection-scoped singleton resources (no item-by-id path — e.g. a
    # site's tenant-identity config or a VPC's routing profile) read,
    # update, and delete through their collection path.
    effective_item_path = item_path or collection_path
    id_param = resource_info.get('id_param') or 'id'
    no_create = overrides.get('no_create', False)
    has_update = resource_info.get('has_update', False)
    has_delete = resource_info.get('has_delete', False)
    version_field = overrides.get('version_field')
    # The HTTP verbs come from the spec: collection PUT is an upsert create
    # and some resources update with PUT instead of PATCH.
    create_verb = {'POST': 'Post', 'PUT': 'Put'}.get(resource_info.get('create_method', 'POST'), 'Post')
    update_verb = {'PATCH': 'Patch', 'PUT': 'Put'}.get(resource_info.get('update_method', 'PATCH'), 'Patch')
    # Singleton resources have no id in their API responses; keep `result`
    # referenced so the assignment still compiles.
    id_assign = ('data.Id = StringFromAPI(result["id"])' if item_path
                 else '_ = result // singleton resource: no id in API responses')

    schema_attrs_lines = [
        '// id is always computed',
        '"id": schema.StringAttribute{Computed: true, Description: "The resource ID."},',
    ]
    field_snake_names = {f['snake_name'] for f in fields}
    for pp in sorted(path_params):
        pp = safe_tf_name(pp)
        if pp not in field_snake_names and pp != 'id':
            fields.append({
                'snake_name': pp, 'pascal_name': snake_to_pascal(pp), 'json_name': pp,
                'go_type': 'types.String', 'tf_attr_type': 'string', 'required': False,
                'read_only': False, 'sensitive': False,
                'description': 'Path parameter: %s.' % pp,
                'enum': None, 'sub_fields': [], 'nested_type_name': None, 'element_go_type': None,
                'in_create': False, 'in_update': False, 'in_response': False,
            })

    # DELETE endpoints can require query parameters (e.g. measured-boot
    # approvals need siteId and selector). The analyzer collects them; make
    # each one an Optional attribute when no request/response field already
    # carries it, so destroy can send it.
    delete_query_params = []
    for param in resource_info.get('delete_query_params', []):
        qname = param.get('name', '')
        sname = safe_tf_name(camel_to_snake(qname))
        delete_query_params.append((qname, sname))
        if sname not in field_snake_names and sname != 'id':
            field_snake_names.add(sname)
            fields.append({
                'snake_name': sname, 'pascal_name': snake_to_pascal(sname), 'json_name': qname,
                'go_type': 'types.String', 'tf_attr_type': 'string', 'required': False,
                'read_only': False, 'sensitive': False,
                'description': param.get('description') or ('Delete parameter: %s.' % sname),
                'enum': None, 'sub_fields': [], 'nested_type_name': None, 'element_go_type': None,
                'in_create': False, 'in_update': False, 'in_response': False,
            })

    # The read route can also require query parameters (e.g. the domain/dns
    # and task/rule item GETs need siteId; a singleton's collection GET can
    # too). Forward them from state; synthesize an attribute when no field
    # carries one, Required because the API rejects the read without it.
    read_query_params = []
    if resource_info.get('has_get_by_id'):
        route_params = resource_info.get('item_query_params', [])
    else:
        route_params = resource_info.get('list_query_params', [])
    for param in route_params:
        qname = param.get('name', '')
        sname = safe_tf_name(camel_to_snake(qname))
        if sname == 'id':
            continue
        read_query_params.append((qname, sname))
        if sname not in field_snake_names:
            field_snake_names.add(sname)
            fields.append({
                'snake_name': sname, 'pascal_name': snake_to_pascal(sname), 'json_name': qname,
                'go_type': 'types.String', 'tf_attr_type': 'string',
                'required': bool(param.get('required')),
                'read_only': False, 'sensitive': False,
                'description': param.get('description') or ('Read parameter: %s.' % sname),
                'enum': None, 'sub_fields': [], 'nested_type_name': None, 'element_go_type': None,
                'in_create': False, 'in_update': False, 'in_response': False,
            })

    for f in fields:
        if f['snake_name'] == 'id':
            continue
        is_pp = f['snake_name'] in path_params
        # Create-only fields (including scope/path parameters) cannot be
        # carried by an in-place update body, so changing them must plan a
        # replacement instead of a PATCH the API would ignore.
        requires_replace = (is_pp or f['snake_name'] in replace_fields
                            or (f.get('in_create') and not f.get('in_update') and not f['read_only']))
        if is_pp:
            # Path/scope parameters address the resource, so they are
            # required (a missing scope can only fail at apply, never at
            # plan) and changing them identifies a different resource.
            schema_attrs_lines.extend(go_schema_attribute(f, required=True, optional=False, computed=False, requires_replace=True))
        elif f['read_only'] or (not f.get('in_create') and not f.get('in_update') and f.get('in_response')):
            schema_attrs_lines.extend(go_schema_attribute(f, required=False, optional=False, computed=True))
        elif f['required']:
            schema_attrs_lines.extend(go_schema_attribute(f, required=True, optional=False, computed=False, requires_replace=requires_replace))
        else:
            schema_attrs_lines.extend(go_schema_attribute(f, required=False, optional=True, computed=True, requires_replace=requires_replace))

    struct_fields_lines = ['\tId types.String `tfsdk:"id"`']
    for f in fields:
        if f['snake_name'] != 'id':
            struct_fields_lines.append(go_struct_field(f))

    nested_struct_lines = go_nested_structs(fields)

    create_body_lines = [l for f in fields if f['snake_name'] in create_field_names and not f['read_only'] for l in go_build_body_field(f)]
    update_body_lines = []
    if version_field:
        update_body_lines += ['body["%s"] = data.%s.ValueString()' % (version_field, snake_to_pascal(version_field))]
    update_body_lines += [l for f in fields if f['snake_name'] in update_field_names and not f['read_only'] and f['snake_name'] != version_field for l in go_build_body_field(f)]
    populate_lines = [l for f in fields if f['snake_name'] != 'id' and f.get('in_response') for l in go_populate_model_field(f)]

    item_path_params = go_path_params(item_path, resource_info)
    collection_path_params = go_path_params(collection_path, resource_info)

    # ImportState: pass ID through; for scoped resources parse composite "scope_id/id"
    scope_fields_list = overrides.get('scope_fields', [])

    # Go rejects unused imports, so the import block is computed per file:
    # attr is needed only when nested AttrTypes() functions are emitted,
    # basetypes only when a single-nested attribute is serialized into a
    # request body, strings only by the composite-ID ImportState, and the
    # planmodifier packages only when an attribute forces replacement.
    std_imports = ['"context"', '"fmt"']
    if scope_fields_list:
        std_imports.append('"strings"')
    repl_mod_types = {
        f['tf_attr_type'] for f in fields
        if (f['snake_name'] in path_params or f['snake_name'] in replace_fields
            or (f.get('in_create') and not f.get('in_update') and not f['read_only']))
        and f['tf_attr_type'] in _PLAN_MODIFIER
    }
    mod_pkgs = sorted({_PLAN_MODIFIER[t][1] for t in repl_mod_types})
    ext_imports = [
        '"github.com/hashicorp/terraform-plugin-framework/diag"',
        '"github.com/hashicorp/terraform-plugin-framework/path"',
        '"github.com/hashicorp/terraform-plugin-framework/resource"',
        '"github.com/hashicorp/terraform-plugin-framework/resource/schema"',
        '"github.com/hashicorp/terraform-plugin-framework/types"',
    ]
    if mod_pkgs:
        ext_imports.append('"github.com/hashicorp/terraform-plugin-framework/resource/schema/planmodifier"')
        ext_imports += ['"github.com/hashicorp/terraform-plugin-framework/resource/schema/%s"' % pkg for pkg in mod_pkgs]
    if nested_struct_lines:
        ext_imports.insert(0, '"github.com/hashicorp/terraform-plugin-framework/attr"')
    if any(f['tf_attr_type'] == 'single_nested' and (f.get('in_create') or f.get('in_update')) and not f['read_only'] for f in fields):
        ext_imports.append('"github.com/hashicorp/terraform-plugin-framework/types/basetypes"')
    import_block = '\n\t'.join('\t' + l for l in std_imports) + '\n\n\t' + '\n\t'.join('\t' + l for l in ext_imports)

    schema_attrs = '\n\t\t\t'.join(schema_attrs_lines)
    struct_fields = '\n'.join(struct_fields_lines)
    nested_structs = '\n'.join(nested_struct_lines)
    create_body = '\n\t'.join(create_body_lines) if create_body_lines else '// no create fields'
    update_body = '\n\t'.join(update_body_lines) if update_body_lines else '// no update fields'
    populate = '\n\t'.join(populate_lines + ['_ = diags']) if populate_lines else '_ = diags'

    if scope_fields_list:
        n_parts = len(scope_fields_list) + 1
        empty_checks = ' || '.join('parts[%d] == ""' % i for i in range(n_parts))
        parse_lines = [
            'parts := strings.SplitN(req.ID, "/", %d)' % n_parts,
            # A wrong-arity ID (e.g. a bare UUID) must be rejected before
            # any SetAttribute call, not panic on a missing component.
            'if len(parts) != %d || %s {' % (n_parts, empty_checks),
            '\tresp.Diagnostics.AddError("Invalid import ID", "Expected \\"%s\\", got: \\""+req.ID+"\\"")' % '/'.join(scope_fields_list + ['id']),
            '\treturn',
            '}',
        ]
        for i, sf in enumerate(scope_fields_list):
            parse_lines.append(
                'resp.Diagnostics.Append(resp.State.SetAttribute(ctx, path.Root("%s"), parts[%d])...)' % (sf, i)
            )
        parse_lines.append(
            'resp.Diagnostics.Append(resp.State.SetAttribute(ctx, path.Root("id"), parts[%d])...)' % len(scope_fields_list)
        )
        import_body = '\n\t'.join(parse_lines)
        import_method = safe_format(
            'func (r *{rp}Resource) ImportState(ctx context.Context, req resource.ImportStateRequest, resp *resource.ImportStateResponse) {{\n'
            '\t// Expected format: {scope_fmt}/id\n'
            '\t{import_body}\n'
            '}}',
            rp=resource_pascal,
            scope_fmt='/'.join(scope_fields_list),
            import_body=import_body,
        )
    else:
        import_method = safe_format(
            'func (r *{rp}Resource) ImportState(ctx context.Context, req resource.ImportStateRequest, resp *resource.ImportStateResponse) {{\n'
            '\tresource.ImportStatePassthroughID(ctx, path.Root("id"), req, resp)\n'
            '}}',
            rp=resource_pascal,
        )

    if no_create or not resource_info.get('has_create'):
        create_method = safe_format(
            'func (r *{rp}Resource) Create(ctx context.Context, req resource.CreateRequest, resp *resource.CreateResponse) {{\n'
            '\tresp.Diagnostics.AddError("Create not supported", "This resource does not support creation.")\n'
            '}}', rp=resource_pascal)
    else:
        create_method = safe_format('''\
func (r *{rp}Resource) Create(ctx context.Context, req resource.CreateRequest, resp *resource.CreateResponse) {{
\tvar data {rp}ResourceModel
\tresp.Diagnostics.Append(req.Plan.Get(ctx, &data)...)
\tif resp.Diagnostics.HasError() {{
\t\treturn
\t}}
\tbody := map[string]interface{}{}
\t{create_body}
\turl := r.client.ResolvePath("{cpath}", {cpparams})
\tresult, err := r.client.{create_verb}(ctx, url, body)
\tif err != nil {{
\t\tresp.Diagnostics.AddError("Error creating {tag}", err.Error())
\t\treturn
\t}}
\t{id_assign}
\tdiags := &resp.Diagnostics
\t{populate}
\tresp.Diagnostics.Append(resp.State.Set(ctx, &data)...)
}}''', rp=resource_pascal, tag=tag, cpath=collection_path, cpparams=collection_path_params,
            create_verb=create_verb, create_body=create_body, id_assign=id_assign, populate=populate)

    # Query parameters the read route requires, forwarded from state.
    read_query_lines = ['queryParams := map[string]string{}']
    for qname, sname in read_query_params:
        pn = snake_to_pascal(sname)
        read_query_lines.append(
            'if !data.%s.IsNull() && !data.%s.IsUnknown() && data.%s.ValueString() != "" {'
            ' queryParams["%s"] = data.%s.ValueString() }' % (pn, pn, pn, qname, pn))

    # Read strategy: a direct object GET when the API offers one (an item
    # GET route, or a singleton's object-valued collection GET). When the
    # item route only supports DELETE (e.g. measured-boot approvals), a
    # direct GET would 404 and make every approval look deleted — refresh
    # from the collection list and match the stored ID instead.
    if classify_read(resource_info) in ('item', 'object'):
        read_fetch = safe_format('''\
\turl := r.client.ResolvePath("{ipath}", {ipparams})
{read_query}
\tresult, err := r.client.Get(ctx, url, queryParams)
\tif err != nil {{
\t\tresp.Diagnostics.AddError("Error reading {tag}", err.Error())
\t\treturn
\t}}
\tif result == nil {{
\t\tresp.State.RemoveResource(ctx)
\t\treturn
\t}}''', ipath=effective_item_path, ipparams=go_path_params(effective_item_path, resource_info),
            read_query='\n'.join(read_query_lines), tag=tag)
    else:
        read_fetch = safe_format('''\
\turl := r.client.ResolvePath("{cpath}", {cpparams})
{read_query}
\titems, err := r.client.List(ctx, url, queryParams)
\tif err != nil {{
\t\tresp.Diagnostics.AddError("Error reading {tag}", err.Error())
\t\treturn
\t}}
\tvar result map[string]interface{{}}
\tfor _, item := range items {{
\t\tif id, ok := item["id"].(string); ok && id == data.Id.ValueString() {{
\t\t\tresult = item
\t\t\tbreak
\t\t}}
\t}}
\tif result == nil {{
\t\tresp.State.RemoveResource(ctx)
\t\treturn
\t}}''', cpath=collection_path or effective_item_path,
            cpparams=go_path_params(collection_path or effective_item_path, resource_info),
            read_query='\n'.join(read_query_lines), tag=tag)

    read_method = safe_format('''\
func (r *{rp}Resource) Read(ctx context.Context, req resource.ReadRequest, resp *resource.ReadResponse) {{
\tvar data {rp}ResourceModel
\tresp.Diagnostics.Append(req.State.Get(ctx, &data)...)
\tif resp.Diagnostics.HasError() {{
\t\treturn
\t}}
{read_fetch}
\t{id_assign}
\tdiags := &resp.Diagnostics
\t{populate}
\tresp.Diagnostics.Append(resp.State.Set(ctx, &data)...)
}}''', rp=resource_pascal, tag=tag, read_fetch=read_fetch, id_assign=id_assign, populate=populate)

    if not has_update:
        update_method = safe_format(
            'func (r *{rp}Resource) Update(ctx context.Context, req resource.UpdateRequest, resp *resource.UpdateResponse) {{\n'
            '\tresp.Diagnostics.AddError("Update not supported", "This resource does not support in-place updates.")\n'
            '}}', rp=resource_pascal)
    else:
        update_method = safe_format('''\
func (r *{rp}Resource) Update(ctx context.Context, req resource.UpdateRequest, resp *resource.UpdateResponse) {{
\tvar data {rp}ResourceModel
\tresp.Diagnostics.Append(req.Plan.Get(ctx, &data)...)
\tif resp.Diagnostics.HasError() {{
\t\treturn
\t}}
\t// The plan's computed `id` (and any computed path value) can still be
\t// unknown during Update; prior state is the only source that can address
\t// the existing resource. The request body still comes from the plan.
\tvar state {rp}ResourceModel
\tresp.Diagnostics.Append(req.State.Get(ctx, &state)...)
\tif resp.Diagnostics.HasError() {{
\t\treturn
\t}}
\tbody := map[string]interface{}{}
\t{update_body}
\turl := r.client.ResolvePath("{ipath}", {ipparams})
\tresult, err := r.client.{update_verb}(ctx, url, body)
\tif err != nil {{
\t\tresp.Diagnostics.AddError("Error updating {tag}", err.Error())
\t\treturn
\t}}
\tif result != nil {{
\t\t{id_assign}
\t\tdiags := &resp.Diagnostics
\t\t{populate}
\t}} else {{
\t\t// Empty success response (HTTP 204): keep the plan values and the
\t\t// prior ID instead of overwriting state with nulls.
\t\tdata.Id = state.Id
\t}}
\tresp.Diagnostics.Append(resp.State.Set(ctx, &data)...)
}}''', rp=resource_pascal, tag=tag, ipath=effective_item_path, ipparams=go_path_params(effective_item_path, resource_info, 'state'),
            update_body=update_body, update_verb=update_verb, id_assign=id_assign, populate=populate)

    if not has_delete:
        delete_method = safe_format(
            'func (r *{rp}Resource) Delete(ctx context.Context, req resource.DeleteRequest, resp *resource.DeleteResponse) {{\n'
            '\tresp.Diagnostics.AddError("Delete not supported", "This resource does not support deletion.")\n'
            '}}', rp=resource_pascal)
    else:
        delete_body_fields = list(overrides.get('delete_body_fields', []))
        delete_schema = resource_info.get('delete_schema')
        if delete_schema and 'properties' in delete_schema:
            for pname in delete_schema['properties']:
                sn = camel_to_snake(pname)
                if sn not in delete_body_fields:
                    delete_body_fields.append(sn)

        if delete_body_fields:
            del_body_lines = ['body := map[string]interface{}{}']
            for f in fields:
                if f['snake_name'] in delete_body_fields:
                    del_body_lines.extend(go_build_body_field(f))
            body_expr = 'body'
        else:
            del_body_lines = []
            body_expr = 'nil'

        # Required delete query parameters (e.g. measured-boot selector)
        # are sent from state; only set values are forwarded.
        del_body_lines.append('queryParams := map[string]string{}')
        for qname, sname in delete_query_params:
            pn = snake_to_pascal(sname)
            del_body_lines.append(
                'if !data.%s.IsNull() && !data.%s.IsUnknown() && data.%s.ValueString() != "" {'
                ' queryParams["%s"] = data.%s.ValueString() }' % (pn, pn, pn, qname, pn))
        del_body_lines.append('err := r.client.Delete(ctx, url, %s, queryParams)' % body_expr)

        delete_method = safe_format('''\
func (r *{rp}Resource) Delete(ctx context.Context, req resource.DeleteRequest, resp *resource.DeleteResponse) {{
\tvar data {rp}ResourceModel
\tresp.Diagnostics.Append(req.State.Get(ctx, &data)...)
\tif resp.Diagnostics.HasError() {{
\t\treturn
\t}}
\turl := r.client.ResolvePath("{ipath}", {ipparams})
\t{del_body}
\tif err != nil {{
\t\tresp.Diagnostics.AddError("Error deleting {tag}", err.Error())
\t}}
}}''', rp=resource_pascal, tag=tag, ipath=effective_item_path, ipparams=go_path_params(effective_item_path, resource_info),
            del_body='\n\t'.join(del_body_lines))

    return safe_format('''\
// Code generated by contrib/tools/generate/generate.py. Do not edit manually.
// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package provider

import (
{import_block}
)

var _ resource.Resource = &{rp}Resource{{}}
var _ resource.ResourceWithConfigure = &{rp}Resource{{}}
var _ resource.ResourceWithImportState = &{rp}Resource{{}}

func New{rp}Resource() resource.Resource {{
\treturn &{rp}Resource{{}}
}}

type {rp}Resource struct {{
\tclient *Client
}}

type {rp}ResourceModel struct {{
{struct_fields}
}}

{nested_structs}
func (r *{rp}Resource) Metadata(_ context.Context, req resource.MetadataRequest, resp *resource.MetadataResponse) {{
\tresp.TypeName = req.ProviderTypeName + "_{rn}"
}}

func (r *{rp}Resource) Schema(_ context.Context, _ resource.SchemaRequest, resp *resource.SchemaResponse) {{
\tresp.Schema = schema.Schema{{
\t\tDescription: "{desc}",
\t\tAttributes: map[string]schema.Attribute{{
\t\t\t{schema_attrs}
\t\t}},
\t}}
}}

func (r *{rp}Resource) Configure(_ context.Context, req resource.ConfigureRequest, resp *resource.ConfigureResponse) {{
\tif req.ProviderData == nil {{
\t\treturn
\t}}
\tclient, ok := req.ProviderData.(*Client)
\tif !ok {{
\t\tresp.Diagnostics.AddError(
\t\t\t"Unexpected Resource Configure Type",
\t\t\tfmt.Sprintf("Expected *Client, got: %T.", req.ProviderData),
\t\t)
\t\treturn
\t}}
\tr.client = client
}}

{create_method}

{read_method}

{update_method}

{delete_method}

{import_method}

func (r *{rp}Resource) populateModel(ctx context.Context, data *{rp}ResourceModel, result map[string]interface{{}}, diags *diag.Diagnostics) {{
\t{populate}
}}
''',
        rp=resource_pascal, rn=resource_name, desc=description,
        struct_fields=struct_fields,
        nested_structs=nested_structs + '\n' if nested_struct_lines else '',
        schema_attrs=schema_attrs,
        import_block=import_block,
        create_method=create_method, read_method=read_method,
        update_method=update_method, delete_method=delete_method,
        import_method=import_method,
        populate='\n\t'.join(populate_lines + ['_ = diags']) if populate_lines else '_ = diags; _ = ctx; _ = result',
    )


# ---------------------------------------------------------------------------
# Data source file generation
# ---------------------------------------------------------------------------

def generate_datasource_file(resource_info, spec, overrides):
    resource_name = resource_info['resource_name']
    resource_pascal = snake_to_pascal(resource_name)
    tag = resource_info['tag']
    description = go_str(resource_info.get('description') or 'Reads %s data.' % tag)

    response_schema = resource_info.get('response_schema') or {}
    ds_fields = analyze_schema_fields(response_schema, spec, resource_pascal + 'Ds')

    collection_path = resource_info.get('collection_path') or ''
    item_path = resource_info.get('item_path') or ''
    has_list = resource_info.get('has_list', False)
    has_get = resource_info.get('has_get', False)
    # A collection GET that returns a single object (e.g. /tenant/current)
    # is read with Get, not the paginated List.
    list_response_is_object = resource_info.get('list_response_is_object', False)
    # A collection GET whose items are scalars (e.g. the label-key
    # discovery endpoints return a JSON array of strings) exposes a plain
    # typed list, not a nested-object one.
    scalar_items_type = None
    if has_list and not list_response_is_object and response_schema.get('type') in ('string', 'integer', 'boolean'):
        scalar_items_type = {'string': 'String', 'integer': 'Int64', 'boolean': 'Bool'}[response_schema['type']]

    filter_fields = []
    seen_filter = set()
    # Query parameters declared by the GET routes, tagged with the route
    # that declares them — the same rule as the Ansible backend's
    # item_filter_fields: only parameters the target route itself declares
    # are forwarded to it. A collection-only filter must not accompany a
    # by-ID lookup (the item endpoint does not consume it), and an
    # item-only parameter is not a list filter. Some item GETs require
    # scope parameters (e.g. domain/dns needs siteId) — those come from the
    # item route's own declaration.
    list_qnames, item_qnames = route_query_names(resource_info)
    # Route names use plain snake_case; attribute names additionally avoid
    # reserved Terraform words.
    list_qnames = {safe_tf_name(n) for n in list_qnames}
    item_qnames = {safe_tf_name(n) for n in item_qnames}
    for route_key, route_tag in (('list_query_params', 'from_list'),
                                 ('item_query_params', 'from_item')):
        declared = list_qnames if route_tag == 'from_list' else item_qnames
        for param in resource_info.get(route_key, []):
            sname = safe_tf_name(camel_to_snake(param.get('name', '')))
            if sname in seen_filter:
                # Declared by both routes: forwardable to either.
                for ff in filter_fields:
                    if ff['snake_name'] == sname:
                        ff[route_tag] = True
                continue
            seen_filter.add(sname)
            entry = {
                'snake_name': sname, 'pascal_name': snake_to_pascal(sname),
                'json_name': param.get('name', ''), 'go_type': 'types.String', 'tf_attr_type': 'string',
                # Required route parameters must be configured, like the
                # Ansible backend's required filter entries.
                'required': bool(param.get('required')), 'read_only': False, 'is_query': True,
                'description': param.get('description', 'Filter by %s.' % sname),
                'enum': None, 'sub_fields': [], 'nested_type_name': None, 'element_go_type': None,
                'from_list': sname in list_qnames,
                'from_item': sname in item_qnames,
            }
            filter_fields.append(entry)

    for path in (collection_path, item_path):
        for match in _PATH_PARAM_RE.findall(path):
            if match == 'org':
                continue
            sname = safe_tf_name(camel_to_snake(match))
            id_param = resource_info.get('id_param') or 'id'
            if sname == safe_tf_name(camel_to_snake(id_param)) or sname in seen_filter:
                continue
            seen_filter.add(sname)
            filter_fields.append({
                'snake_name': sname, 'pascal_name': snake_to_pascal(sname), 'json_name': match,
                'go_type': 'types.String', 'tf_attr_type': 'string', 'required': False, 'read_only': False,
                'description': 'Path parameter: %s.' % sname,
                'enum': None, 'sub_fields': [], 'nested_type_name': None, 'element_go_type': None,
            })

    filter_snake_names = {ff['snake_name'] for ff in filter_fields}
    ds_fields_deduped = [f for f in ds_fields if f['snake_name'] not in filter_snake_names]

    # List-capable data sources expose every item through a computed
    # `items` attribute so a list query actually returns its results (the
    # previous code fetched the items and discarded them). Object-shaped
    # collection GETs are single reads, not lists, and get no items.
    items_field = None
    if has_list and not list_response_is_object and response_schema and response_schema.get('properties'):
        items_field = {
            'snake_name': 'items', 'pascal_name': 'Items', 'json_name': 'items',
            'go_type': 'types.List', 'tf_attr_type': 'list_nested',
            'nested_type_name': resource_pascal + 'DsItem',
            'sub_fields': ds_fields,
            'required': False, 'read_only': True,
            'description': 'All items returned by the list query.',
            'enum': None, 'element_go_type': None,
        }
        ds_fields_deduped = [f for f in ds_fields_deduped if f['snake_name'] != 'items']

    seen_attrs = set()
    schema_attrs_lines = []
    if has_get and item_path:
        schema_attrs_lines.append('"id": schema.StringAttribute{Optional: true, Computed: true, Description: "ID of the resource to retrieve."},')
        seen_attrs.add('id')
    for ff in filter_fields:
        if ff['snake_name'] not in seen_attrs:
            seen_attrs.add(ff['snake_name'])
            # Required route parameters must be configured: the API rejects
            # the lookup without them (e.g. task_rule siteId).
            if ff.get('required'):
                schema_attrs_lines.extend(go_schema_attribute(ff, required=True, optional=False, computed=False))
            else:
                schema_attrs_lines.extend(go_schema_attribute(ff, required=False, optional=True, computed=True))
    for f in ds_fields_deduped:
        if f['snake_name'] == 'id':
            if 'id' not in seen_attrs:
                schema_attrs_lines.append('"id": schema.StringAttribute{Computed: true, Description: "The resource ID."},')
                seen_attrs.add('id')
            continue
        if f['snake_name'] not in seen_attrs:
            seen_attrs.add(f['snake_name'])
            schema_attrs_lines.extend(go_schema_attribute(f, required=False, optional=False, computed=True))
    if items_field is not None:
        schema_attrs_lines.extend(go_schema_attribute(items_field, required=False, optional=False, computed=True))

    seen_fields = set()
    struct_fields_lines = []
    if has_get and item_path:
        struct_fields_lines.append('\tId types.String `tfsdk:"id"`')
        seen_fields.add('id')
    for ff in filter_fields:
        if ff['snake_name'] not in seen_fields:
            seen_fields.add(ff['snake_name'])
            struct_fields_lines.append(go_struct_field(ff))
    for f in ds_fields_deduped:
        if f['snake_name'] == 'id':
            if 'id' not in seen_fields:
                struct_fields_lines.append('\tId types.String `tfsdk:"id"`')
                seen_fields.add('id')
            continue
        if f['snake_name'] not in seen_fields:
            seen_fields.add(f['snake_name'])
            struct_fields_lines.append(go_struct_field(f))
    if items_field is not None:
        struct_fields_lines.append(go_struct_field(items_field))

    # When `items` is present its sub-field tree is the full ds_fields set
    # (a superset of the deduped fields), so emitting from items_field alone
    # covers every AttrTypes function exactly once.
    if items_field is not None:
        nested_struct_lines = go_nested_structs([items_field])
    else:
        nested_struct_lines = go_nested_structs(ds_fields_deduped)
    populate_lines = [l for f in ds_fields_deduped if f['snake_name'] != 'id' for l in go_populate_model_field(f)]

    item_path_params = go_path_params(item_path, resource_info)
    collection_path_params = go_path_params(collection_path, resource_info)
    schema_attrs = '\n\t\t\t'.join(schema_attrs_lines)
    struct_fields = '\n'.join(struct_fields_lines)
    nested_structs = '\n'.join(nested_struct_lines)
    populate = '\n\t'.join(populate_lines + ['_ = diags']) if populate_lines else '_ = diags; _ = ctx; _ = result'

    # Populates data.Items from a []map[string]interface{} list result.
    items_assign = (
        'lv_items, d_items := types.ListValueFrom(ctx, types.ObjectType{AttrTypes: %sAttrTypes()}, items)\n'
        'resp.Diagnostics.Append(d_items...)\n'
        'data.Items = lv_items' % items_field['nested_type_name']
    ) if items_field is not None else '_ = items'

    # Go rejects unused imports: attr is needed only when nested AttrTypes()
    # functions are emitted; data sources never use path/basetypes/strings.
    std_imports = ['"context"', '"fmt"']
    ext_imports = [
        '"github.com/hashicorp/terraform-plugin-framework/datasource"',
        '"github.com/hashicorp/terraform-plugin-framework/datasource/schema"',
        '"github.com/hashicorp/terraform-plugin-framework/diag"',
        '"github.com/hashicorp/terraform-plugin-framework/types"',
    ]
    if nested_struct_lines:
        ext_imports.insert(0, '"github.com/hashicorp/terraform-plugin-framework/attr"')
    import_block = '\n\t'.join('\t' + l for l in std_imports) + '\n\n\t' + '\n\t'.join('\t' + l for l in ext_imports)

    # Configured filters are forwarded by both list paths (list-only and
    # the id+list dual data source); only set values are sent.
    def _filter_params_code(indent, route=None):
        selected = [ff for ff in filter_fields
                    if route is None or ff.get(route)]
        lines = [
            'if !data.{p}.IsNull() && !data.{p}.IsUnknown() && data.{p}.ValueString() != "" {{ queryParams["{j}"] = data.{p}.ValueString() }}'.format(
                p=ff['pascal_name'], j=ff['json_name'])
            for ff in selected
        ]
        if not lines:
            return '\n' + indent + '// no filter params'
        return ''.join('\n' + indent + line for line in lines)

    if scalar_items_type is not None:
        elem_go = {'String': 'types.StringType', 'Int64': 'types.Int64Type', 'Bool': 'types.BoolType'}[scalar_items_type]
        read_body = safe_format('''\
\turl := d.client.ResolvePath("{cpath}", {cpparams})
\tqueryParams := map[string]string{{}}{filters}
\tvals, err := d.client.ListScalars(ctx, url, queryParams)
\tif err != nil {{
\t\tresp.Diagnostics.AddError("Error listing {tag}", err.Error())
\t\treturn
\t}}
\tlv_items, d_items := types.ListValueFrom(ctx, {elem}, vals)
\tresp.Diagnostics.Append(d_items...)
\tdata.Items = lv_items''',
            cpath=collection_path, cpparams=collection_path_params, tag=tag,
            elem=elem_go, filters=_filter_params_code('\n\t', route='from_list'))
        # A scalar collection exposes its filters plus one computed list
        # attribute; there is no by-ID lookup and no nested object model.
        scalar_schema = []
        scalar_struct = []
        for ff in filter_fields:
            if ff.get('required'):
                scalar_schema.extend(go_schema_attribute(ff, required=True, optional=False, computed=False))
            else:
                scalar_schema.extend(go_schema_attribute(ff, required=False, optional=True, computed=True))
            scalar_struct.append(go_struct_field(ff))
        scalar_schema += ['"items": schema.ListAttribute{',
                          '\tElementType: %s,' % elem_go,
                          '\tComputed:    true,',
                          '\tDescription: "All items returned by the query.",',
                          '},']
        scalar_struct.append('\tItems types.List `tfsdk:"items"`')
        schema_attrs_lines = scalar_schema
        struct_fields_lines = scalar_struct
        nested_struct_lines = []
        populate = '_ = diags; _ = ctx; _ = result'
        # The joins above ran before this branch; re-derive them.
        schema_attrs = '\n\t\t\t'.join(schema_attrs_lines)
        struct_fields = '\n'.join(struct_fields_lines)
        nested_structs = ''
    elif has_get and item_path:
        read_body = safe_format('''\
\tif !data.Id.IsNull() && !data.Id.IsUnknown() && data.Id.ValueString() != "" {{
\t\turl := d.client.ResolvePath("{ipath}", {ipparams})
\t\tqueryParams := map[string]string{{}}{id_filters}
\t\tresult, err := d.client.Get(ctx, url, queryParams)
\t\tif err != nil {{
\t\t\tresp.Diagnostics.AddError("Error reading {tag}", err.Error())
\t\t\treturn
\t\t}}
\t\tif result == nil {{
\t\t\tresp.Diagnostics.AddError("{tag} not found", "No resource found with the given id.")
\t\t\treturn
\t\t}}
\t\tdata.Id = StringFromAPI(result["id"])
\t\tdiags := &resp.Diagnostics
\t\t{populate}
\t}} else if {has_list} {{
\t\turl := d.client.ResolvePath("{cpath}", {cpparams})
\t\tqueryParams := map[string]string{{}}{filter_params}
\t\titems, err := d.client.List(ctx, url, queryParams)
\t\tif err != nil {{
\t\t\tresp.Diagnostics.AddError("Error listing {tag}", err.Error())
\t\t\treturn
\t\t}}
\t\t{items_assign}
\t\tif len(items) > 0 {{
\t\t\tresult := items[0]
\t\t\tdata.Id = StringFromAPI(result["id"])
\t\t\tdiags := &resp.Diagnostics
\t\t\t{populate}
\t\t}}
\t}}''',
            ipath=item_path, ipparams=item_path_params, id_filters=_filter_params_code('\n\t\t', route='from_item'),
            cpath=collection_path, cpparams=collection_path_params,
            tag=tag, has_list=str(has_list).lower(),
            items_assign=items_assign,
            filter_params=_filter_params_code('\n\t\t', route='from_list'),
            populate='\n\t\t'.join(populate_lines + ['_ = diags']) if populate_lines else '_ = diags',
        )
    elif list_response_is_object:
        # The collection GET returns a single object (e.g. /tenant/current):
        # read it directly, not through the paginated list client.
        read_body = safe_format('''\
\turl := d.client.ResolvePath("{cpath}", {cpparams})
\tqueryParams := map[string]string{{}}{obj_filters}
\tresult, err := d.client.Get(ctx, url, queryParams)
\tif err != nil {{
\t\tresp.Diagnostics.AddError("Error reading {tag}", err.Error())
\t\treturn
\t}}
\tif result == nil {{
\t\tresp.Diagnostics.AddError("{tag} not found", "The resource does not exist.")
\t\treturn
\t}}
\tdiags := &resp.Diagnostics
\t{populate}''',
            cpath=collection_path, cpparams=collection_path_params, tag=tag,
            obj_filters=_filter_params_code('\n\t', route='from_list'),
            populate='\n\t'.join(populate_lines + ['_ = diags']) if populate_lines else '_ = diags',
        )
    elif has_list:
        read_body = safe_format('''\
\turl := d.client.ResolvePath("{cpath}", {cpparams})
\tqueryParams := map[string]string{{}}{filter_params}
\titems, err := d.client.List(ctx, url, queryParams)
\tif err != nil {{
\t\tresp.Diagnostics.AddError("Error listing {tag}", err.Error())
\t\treturn
\t}}
\t{items_assign}''',
            cpath=collection_path, cpparams=collection_path_params, tag=tag,
            items_assign=items_assign,
            filter_params=_filter_params_code('\n\t', route='from_list'),
        )
    else:
        read_body = '\t// singleton resource'

    return safe_format('''\
// Code generated by contrib/tools/generate/generate.py. Do not edit manually.
// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package provider

import (
{import_block}
)

var _ datasource.DataSource = &{rp}DataSource{{}}
var _ datasource.DataSourceWithConfigure = &{rp}DataSource{{}}

func New{rp}DataSource() datasource.DataSource {{
\treturn &{rp}DataSource{{}}
}}

type {rp}DataSource struct {{
\tclient *Client
}}

type {rp}DataSourceModel struct {{
{struct_fields}
}}

{nested_structs}
func (d *{rp}DataSource) Metadata(_ context.Context, req datasource.MetadataRequest, resp *datasource.MetadataResponse) {{
\tresp.TypeName = req.ProviderTypeName + "_{rn}"
}}

func (d *{rp}DataSource) Schema(_ context.Context, _ datasource.SchemaRequest, resp *datasource.SchemaResponse) {{
\tresp.Schema = schema.Schema{{
\t\tDescription: "{desc}",
\t\tAttributes: map[string]schema.Attribute{{
\t\t\t{schema_attrs}
\t\t}},
\t}}
}}

func (d *{rp}DataSource) Configure(_ context.Context, req datasource.ConfigureRequest, resp *datasource.ConfigureResponse) {{
\tif req.ProviderData == nil {{
\t\treturn
\t}}
\tclient, ok := req.ProviderData.(*Client)
\tif !ok {{
\t\tresp.Diagnostics.AddError(
\t\t\t"Unexpected DataSource Configure Type",
\t\t\tfmt.Sprintf("Expected *Client, got: %T.", req.ProviderData),
\t\t)
\t\treturn
\t}}
\td.client = client
}}

func (d *{rp}DataSource) Read(ctx context.Context, req datasource.ReadRequest, resp *datasource.ReadResponse) {{
\tvar data {rp}DataSourceModel
\tresp.Diagnostics.Append(req.Config.Get(ctx, &data)...)
\tif resp.Diagnostics.HasError() {{
\t\treturn
\t}}

{read_body}

\tresp.Diagnostics.Append(resp.State.Set(ctx, &data)...)
}}

func (d *{rp}DataSource) populateModel(ctx context.Context, data *{rp}DataSourceModel, result map[string]interface{{}}, diags *diag.Diagnostics) {{
\t{populate}
}}
''',
        rp=resource_pascal, rn=resource_name, desc=description,
        struct_fields=struct_fields,
        nested_structs=nested_structs + '\n' if nested_struct_lines else '',
        schema_attrs=schema_attrs, read_body=read_body, populate=populate,
        import_block=import_block,
    )


# ---------------------------------------------------------------------------
# Registry file generation
# ---------------------------------------------------------------------------

def generate_registry_file(resource_names, datasource_names):
    resource_constructors = '\n\t\t'.join(
        'New%sResource,' % snake_to_pascal(name) for name in sorted(resource_names)
    )
    datasource_constructors = '\n\t\t'.join(
        'New%sDataSource,' % snake_to_pascal(name) for name in sorted(datasource_names)
    )
    return '''\
// Code generated by contrib/tools/generate/generate.py. Do not edit manually.
// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package provider

import (
\t"github.com/hashicorp/terraform-plugin-framework/datasource"
\t"github.com/hashicorp/terraform-plugin-framework/resource"
)

func providerResources() []func() resource.Resource {
\treturn []func() resource.Resource{
\t\t%s
\t}
}

func providerDataSources() []func() datasource.DataSource {
\treturn []func() datasource.DataSource{
\t\t%s
\t}
}
''' % (resource_constructors, datasource_constructors)


# ---------------------------------------------------------------------------
# Main entry point
# ---------------------------------------------------------------------------

def generate(spec, output_dir, root=None, dry_run=False, **kwargs):
    """Generate all Terraform provider Go files from the OpenAPI spec.

    ``root`` is accepted for backend-protocol compatibility and ignored: the
    Terraform backend commits no generated surface, so there is no in-repo
    artifact to keep in sync. Accuracy is enforced by the coverage test
    (spec + skip policy must yield the generated file set) and by building
    the generated code, not by drift-checking a committed snapshot.
    """
    spec_version = spec.get('info', {}).get('version', 'unknown')
    print('Spec version: %s' % spec_version)

    groups = group_paths_by_tag(spec, SKIP_PATHS, SKIP_TAGS, tag_to_resource_name)

    if not dry_run:
        os.makedirs(output_dir, exist_ok=True)
        # Remove files left over from prior generation runs — the committed
        # scaffolding (client.go, provider.go) is preserved; only generated
        # name patterns are cleaned so renamed or removed resources cannot
        # linger in the provider build.
        for stale_pattern in ('resource_*.go', 'data_source_*.go', 'resources_registry.go'):
            for stale in glob.glob(os.path.join(output_dir, stale_pattern)):
                os.remove(stale)

    resource_names = []
    datasource_names = []
    generated = []

    for tag, group in sorted(groups.items()):
        # common.py uses module_name; alias it as resource_name for this backend
        resource_name = group['module_name']
        group = dict(group, resource_name=resource_name)
        overrides = RESOURCE_OVERRIDES.get(resource_name, {})
        is_read_only = tag in READ_ONLY_TAGS
        resource_info = analyze_resource(tag, group, spec)
        resource_info['resource_name'] = resource_info.pop('module_name', resource_name)

        has_readable = resource_info.get('has_list') or resource_info.get('has_get')
        has_writable = resource_info.get('has_create') or resource_info.get('has_update') or resource_info.get('has_delete')

        # A declarative resource must be readable: Read has to refresh state
        # from the API, so a tag whose only operations are writes (imperative
        # actions like decommission, reset, or task control; upserts without
        # a GET) is not a Terraform resource. Applying such a tag as a
        # resource would run the action on create and then fail destroy with
        # "Delete not supported" — exactly the machine-decommission failure
        # called out in review of the original PR. Tags that are readable
        # but whose writes trigger one-shot operations (validation runs,
        # task runs, credential rotations) are excluded per-resource with
        # `no_resource`: their GET stays available as a data source.
        no_resource = overrides.get('no_resource', False)
        if is_read_only or no_resource:
            if has_readable:
                filename = 'data_source_%s.go' % resource_name
                datasource_names.append(resource_name)
                if dry_run:
                    print('  [data-source] %s' % filename)
                else:
                    code = generate_datasource_file(resource_info, spec, overrides)
                    with open(os.path.join(output_dir, filename), 'w') as fh:
                        fh.write(code)
                    print('  Generated %s' % filename)
                    generated.append(filename)
        else:
            if has_writable and has_readable:
                filename = 'resource_%s.go' % resource_name
                resource_names.append(resource_name)
                if dry_run:
                    print('  [resource] %s' % filename)
                else:
                    code = generate_resource_file(resource_info, spec, overrides)
                    with open(os.path.join(output_dir, filename), 'w') as fh:
                        fh.write(code)
                    print('  Generated %s' % filename)
                    generated.append(filename)

            if has_readable:
                filename = 'data_source_%s.go' % resource_name
                datasource_names.append(resource_name)
                if dry_run:
                    print('  [data-source] %s' % filename)
                else:
                    code = generate_datasource_file(resource_info, spec, overrides)
                    with open(os.path.join(output_dir, filename), 'w') as fh:
                        fh.write(code)
                    print('  Generated %s' % filename)
                    generated.append(filename)

    if not dry_run:
        registry_code = generate_registry_file(resource_names, datasource_names)
        registry_path = os.path.join(output_dir, 'resources_registry.go')
        with open(registry_path, 'w') as fh:
            fh.write(registry_code)
        print('  Generated resources_registry.go')
        generated.append('resources_registry.go')

    print('\nGenerated %d Go files (%d resources, %d data sources).' % (
        len(generated), len(resource_names), len(datasource_names)))
    return sorted(generated)
