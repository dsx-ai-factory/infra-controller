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
    PATH_TAG_OVERRIDES,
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


def get_schema_type(schema, spec=None):
    t = schema.get('type')
    if isinstance(t, list):
        non_null = [x for x in t if x != 'null']
        return non_null[0] if non_null else 'string'
    if t:
        return t
    # No top-level type: an object-or-null oneOf (e.g. a task-rule step's
    # retry) is an object, not a string — resolve before defaulting.
    if spec is not None and ('oneOf' in schema or 'allOf' in schema):
        merged = resolve_composition(schema, spec)
        if merged and merged.get('type') == 'object':
            return 'object'
    return 'string'


def safe_format(template, **kwargs):
    """Substitute {key} placeholders without interpreting Go-style {} braces.

    The template's ``{{``/``}}`` escapes are resolved before substitution so
    that Go code in the substituted values passes through verbatim — nested
    closing braces like ``AttrTypes()}}`` in generated type expressions must
    survive intact. Placeholders are matched only against the original
    template in one pass, so placeholder-like text inside a replacement
    value (an API summary saying ``Use {rn} as a label``) is never
    re-substituted.
    """
    resolved = template.replace('{{', '\x00').replace('}}', '\x01')
    keys = sorted(kwargs.keys(), key=lambda x: -len(x))
    pattern = re.compile('{(' + '|'.join(re.escape(k) for k in keys) + ')}') if keys else None
    parts = []
    pos = 0
    for m in (pattern.finditer(resolved) if pattern else []):
        parts.append(resolved[pos:m.start()])
        parts.append(str(kwargs[m.group(1)]))
        pos = m.end()
    parts.append(resolved[pos:])
    return ''.join(parts).replace('\x00', '{').replace('\x01', '}')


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
    schema_type = get_schema_type(prop_schema, spec)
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
        ap = prop_schema['additionalProperties']
        if isinstance(ap, dict) and ap.get('type') == 'string':
            base.update({'go_type': 'types.Map', 'tf_attr_type': 'map_string'})
        else:
            # A freeform object whose values are not declared as strings
            # (Operation Rule action parameters carry arrays and booleans):
            # a string map cannot express them, so expose the JSON text
            # itself (the jsonencode/jsondecode idiom) and preserve the
            # value types on the wire.
            base.update({'go_type': 'types.String', 'tf_attr_type': 'json_object'})
    elif schema_type == 'object':
        # An object-or-null oneOf (a task rule's retry policy) carries its
        # properties in the branches: resolve before looking for them.
        nested_props = prop_schema
        if 'properties' not in nested_props and ('oneOf' in nested_props or 'allOf' in nested_props):
            nested_props = resolve_composition(nested_props, spec) or nested_props
        if 'properties' in nested_props:
            nested_name = resource_pascal + pascal_name
            sub_fields = analyze_schema_fields(nested_props, spec, nested_name)
            base.update({
                'go_type': 'types.Object',
                'tf_attr_type': 'single_nested',
                'nested_type_name': nested_name,
                'sub_fields': sub_fields,
            })
        else:
            # A freeform map or an unresolvable object.
            base.update({'go_type': 'types.String', 'tf_attr_type': 'string'})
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
            if flag == 'in_update' and prop_name in required_fields \
                    and not field_map[snake_name].get('in_create'):
                # Required by the update request but absent from create:
                # a concurrency token (the SSH Key Group version) that the
                # API assigns. It cannot be required user configuration —
                # a new resource has no value — so it stays computed and
                # the update body serializes the prior state value.
                field_map[snake_name]['required'] = False
                field_map[snake_name]['update_required'] = True

    add_fields(resource_info.get('create_schema'), 'in_create')
    add_fields(resource_info.get('update_schema'), 'in_update')
    add_fields(resource_info.get('response_schema'), 'in_response')

    # Scope parameters come from the path, excluding the resource's own ID
    # placeholder (substituted from the computed `id`, never configured)
    # and the org. The ID placeholder must not become a required input:
    # the documented configuration does not set it.
    id_param = resource_info.get('id_param')
    path_params = set()
    for path in (resource_info.get('collection_path') or '', resource_info.get('item_path') or ''):
        for attr in path_param_attr_names(path, id_param).values():
            if attr != 'id':
                path_params.add(attr)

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

    if t in ('string', 'int64', 'bool', 'float64', 'json_object'):
        attr_type = {'string': 'schema.StringAttribute', 'int64': 'schema.Int64Attribute',
                     'bool': 'schema.BoolAttribute', 'float64': 'schema.Float64Attribute',
                     'json_object': 'schema.StringAttribute'}[t]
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
        # Children are read-only only when the parent itself is not
        # configurable: an Optional+Computed parent (routing profile
        # overrides) has writable children.
        nested_attrs = go_schema_attrs_block(field['sub_fields'], computed_only=computed and not optional)
        lines = ['"%s": schema.ListNestedAttribute{' % field['snake_name'],
                 '\tRequired:       %s,' % req_str, '\tOptional:       %s,' % opt_str,
                 '\tComputed:       %s,' % comp_str, *repl_lines, *sens_lines,
                 '\tDescription:    "%s",' % desc,
                 '\tNestedObject:   schema.NestedAttributeObject{',
                 '\t\tAttributes: map[string]schema.Attribute{']
        for line in nested_attrs:
            lines.append('\t\t\t' + line)
        lines += ['\t\t},', '\t},', '},']
        return lines
    elif t == 'single_nested':
        nested_attrs = go_schema_attrs_block(field['sub_fields'], computed_only=computed and not optional)
        lines = ['"%s": schema.SingleNestedAttribute{' % field['snake_name'],
                 '\tRequired:       %s,' % req_str, '\tOptional:       %s,' % opt_str,
                 '\tComputed:       %s,' % comp_str, *repl_lines, *sens_lines,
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


def _typed_null_expr(field):
    """The typed null for a field's declared Terraform type. A null of the
    wrong type makes types.ObjectValue reject the whole row."""
    t = field['tf_attr_type']
    return {
        'string': 'types.StringNull()',
        'int64': 'types.Int64Null()',
        'bool': 'types.BoolNull()',
        'float64': 'types.Float64Null()',
        'map_string': 'types.MapNull(types.StringType)',
        'list_string': 'types.ListNull(types.StringType)',
        'list_int64': 'types.ListNull(types.Int64Type)',
        'list_bool': 'types.ListNull(types.BoolType)',
        'list_nested': 'types.ListNull(types.ObjectType{AttrTypes: %sAttrTypes()})' % field['nested_type_name'],
        'single_nested': 'types.ObjectNull(%sAttrTypes())' % field['nested_type_name'],
    }.get(t, 'types.StringNull()')


def _scalar_from_api(field, map_var):
    """Conversion expression for a scalar field from an API map (absent
    values become typed nulls)."""
    t = field['tf_attr_type']
    return {
        'string': 'StringFromAPI(%s["%s"])' % (map_var, field['json_name']),
        'int64': 'Int64FromAPI(%s["%s"])' % (map_var, field['json_name']),
        'bool': 'BoolFromAPI(%s["%s"])' % (map_var, field['json_name']),
        'float64': 'Float64FromAPI(%s["%s"])' % (map_var, field['json_name']),
    }.get(t)


def _populate_stmts(field, source_var, target, indent, diags_expr='diags'):
    """Statements assigning the converted value of one field to `target`
    (a model attribute or an attrs-map entry). Raw Go maps are rejected by
    terraform-plugin-framework as object values, so nested objects are
    built field-by-field into map[string]attr.Value with the direct
    ObjectValue/ListValue constructors; complex children recurse. Absent
    values become typed nulls of the declared type; an empty list is a
    known empty list, not a null one."""
    t = field['tf_attr_type']
    sn = field['snake_name']
    jn = field['json_name']
    scalar = _scalar_from_api(field, source_var)
    if scalar:
        return [indent + '%s = %s' % (target, scalar)]

    def attrs_stmts(sub_fields, map_var, attrs_var, ind, prior_attrs=None):
        lines = [ind + '%s := map[string]attr.Value{}' % attrs_var]
        for sf in sub_fields:
            sub_target = '%s["%s"]' % (attrs_var, sf['snake_name'])
            if sf.get('sensitive') and prior_attrs:
                # A write-only child (a client secret the API returns only
                # as a hash): when the response omits it, keep the prior
                # model value instead of nulling it — a nulled secret makes
                # every refresh plan a full-replacement write.
                lines.append(
                    ind + '\tif _, ok := %s["%s"]; ok {' % (map_var, sf['json_name']))
                lines += _populate_stmts(sf, map_var, sub_target, ind + '\t\t', diags_expr)
                lines.append(
                    ind + '\t} else if pv_%s, ok := %s["%s"]; ok {' % (sf['snake_name'], prior_attrs, sf['snake_name']))
                lines.append(
                    ind + '\t\t%s = pv_%s' % (sub_target, sf['snake_name']))
                lines.append(ind + '\t} else {')
                lines.append(ind + '\t\t%s = %s' % (sub_target, _typed_null_expr(sf)))
                lines.append(ind + '\t}')
            else:
                lines += _populate_stmts(sf, map_var, sub_target, ind + '\t', diags_expr)
        return lines

    if t == 'list_nested':
        nested_type = field['nested_type_name']
        m = 'm_%s' % sn
        attrs = 'attrs_%s' % sn
        elems = 'elems_%s' % sn
        has_sensitive = any(sf.get('sensitive') for sf in field['sub_fields'])
        # A stable identifying field for matching prior items when the API
        # redacts sensitive children: the first non-sensitive scalar.
        key_sf = next((sf for sf in field['sub_fields']
                       if not sf.get('sensitive') and sf['tf_attr_type'] == 'string'), None)
        lines = [
            indent + 'if rawItems_%s, ok := %s["%s"].([]interface{}); ok && rawItems_%s != nil {' % (sn, source_var, jn, sn),
            indent + '\t%s := []attr.Value{}' % elems,
        ]
        prior_items = None
        if has_sensitive and key_sf and target.startswith('data.'):
            # Match each response item to the prior state item by the
            # stable key — never by position, which can assign a redacted
            # token to a different artifact after reordering.
            prior_items = 'priorItems_%s' % sn
            lines += [
                indent + '\t%s := data.%s.Elements()' % (prior_items, field['pascal_name']),
            ]
        lines += [
            indent + '\tfor _, raw_%s := range rawItems_%s {' % (sn, sn),
            indent + '\t\t%s, _ := raw_%s.(map[string]interface{})' % (m, sn),
            indent + '\t\tif %s == nil { %s = map[string]interface{}{} }' % (m, m),
        ]
        if prior_items:
            kn = key_sf['json_name']
            lines += [
                indent + '\t\tvar priorObj_%s types.Object' % sn,
                indent + '\t\tfor _, pe_%s := range %s {' % (sn, prior_items),
                indent + '\t\t\tif po_%s, ok := pe_%s.(types.Object); ok {' % (sn, sn),
                indent + '\t\t\t\tif pk_%s, ok := po_%s.Attributes()["%s"].(types.String); ok && pk_%s.ValueString() == %s["%s"] {' % (sn, sn, key_sf['snake_name'], sn, m, kn),
                indent + '\t\t\t\t\tpriorObj_%s = po_%s' % (sn, sn),
                indent + '\t\t\t\t\tbreak',
                indent + '\t\t\t\t}',
                indent + '\t\t\t}',
                indent + '\t\t}',
                indent + '\t\t_ = priorObj_%s' % sn,
            ]
        sub_prior = ("priorObj_%s.Attributes()" % sn) if prior_items else None
        lines += attrs_stmts(field['sub_fields'], m, attrs, indent + '\t\t', prior_attrs=sub_prior)
        lines += [
            indent + '\t\tobj_%s, d_%s := types.ObjectValue(%sAttrTypes(), %s)' % (sn, sn, nested_type, attrs),
            indent + '\t\t%s.Append(d_%s...)' % (diags_expr, sn),
            indent + '\t\t%s = append(%s, obj_%s)' % (elems, elems, sn),
            indent + '\t}',
            indent + '\tlv_%s, d_%s := types.ListValue(types.ObjectType{AttrTypes: %sAttrTypes()}, %s)' % (sn, sn, nested_type, elems),
            indent + '\t%s.Append(d_%s...)' % (diags_expr, sn),
            indent + '\t%s = lv_%s' % (target, sn),
            indent + '} else {',
            indent + '\t%s = %s' % (target, _typed_null_expr(field)),
            indent + '}',
        ]
        return lines

    if t == 'single_nested':
        nested_type = field['nested_type_name']
        attrs = 'attrs_%s' % sn
        raw = 'rawObj_%s' % sn
        lines = [
            indent + 'if %s, ok := %s["%s"].(map[string]interface{}); ok {' % (raw, source_var, jn),
        ]
        # On the resource Read path the model attribute already holds the
        # prior state; its children are the prior values for write-only
        # fields the response redacts.
        prior = ("data.%s.Attributes()" % field['pascal_name']) if target.startswith('data.') else None
        lines += attrs_stmts(field['sub_fields'], raw, attrs, indent + '\t', prior_attrs=prior)
        lines += [
            indent + '\tov_%s, d_%s := types.ObjectValue(%sAttrTypes(), %s)' % (sn, sn, nested_type, attrs),
            indent + '\t%s.Append(d_%s...)' % (diags_expr, sn),
            indent + '\t%s = ov_%s' % (target, sn),
            indent + '} else {',
            indent + '\t%s = %s' % (target, _typed_null_expr(field)),
            indent + '}',
        ]
        return lines

    if t in ('list_string', 'list_int64', 'list_bool'):
        elem = {'list_string': 'types.StringType', 'list_int64': 'types.Int64Type',
                'list_bool': 'types.BoolType'}[t]
        helper = {'list_string': 'StringSliceFromAPI', 'list_int64': 'Int64SliceFromAPI',
                  'list_bool': 'BoolSliceFromAPI'}[t]
        sl = 'sl_%s' % sn
        return [
            indent + 'if %s := %s(%s["%s"]); %s != nil {' % (sl, helper, source_var, jn, sl),
            indent + '\tlv_%s, d_%s := types.ListValueFrom(ctx, %s, %s)' % (sn, sn, elem, sl),
            indent + '\t%s.Append(d_%s...)' % (diags_expr, sn),
            indent + '\t%s = lv_%s' % (target, sn),
            indent + '} else {',
            indent + '\t%s = %s' % (target, _typed_null_expr(field)),
            indent + '}',
        ]

    if t == 'json_object':
        jb = 'jb_%s' % sn




        lines = [
            indent + 'if %s, ok := %s["%s"]; ok && %s != nil {' % (jb, source_var, jn, jb),
            indent + '\tb_%s, _ := json.Marshal(%s)' % (sn, jb),
            indent + '\tnewText_%s := string(b_%s)' % (sn, sn),
        ]
        if target.startswith('data.'):
            # Cosmetic marshaling differences (spacing, key order) must
            # not plan changes: keep the prior string when its decoded
            # object is equal. Only a model field on the Read path holds
            # prior state; items rows store the response text directly.
            lines += [
                indent + '\tif priorText_%s := %s; !priorText_%s.IsNull() {' % (sn, target, sn),
                indent + '\t\tvar priorObj_%s, newObj_%s interface{}' % (sn, sn),
                indent + '\t\tif json.Unmarshal([]byte(priorText_%s.ValueString()), &priorObj_%s) == nil && json.Unmarshal([]byte(newText_%s), &newObj_%s) == nil && reflect.DeepEqual(priorObj_%s, newObj_%s) {' % (sn, sn, sn, sn, sn, sn),
                indent + '\t\t\t%s = priorText_%s' % (target, sn),
                indent + '\t\t} else {',
                indent + '\t\t\t%s = types.StringValue(newText_%s)' % (target, sn),
                indent + '\t\t}',
                indent + '\t} else {',
                indent + '\t\t%s = types.StringValue(newText_%s)' % (target, sn),
                indent + '\t}',
            ]
        else:
            lines.append(indent + '\t%s = types.StringValue(newText_%s)' % (target, sn))
        lines += [
            indent + '} else {',
            indent + '\t%s = types.StringNull()' % target,
            indent + '}',
        ]
        return lines

    if t == 'map_string':
        mv = 'mv_%s' % sn
        return [
            indent + 'if %s := StringMapFromAPI(%s["%s"]); %s != nil {' % (mv, source_var, jn, mv),
            indent + '\tmv2_%s, d_%s := types.MapValueFrom(ctx, types.StringType, %s)' % (sn, sn, mv),
            indent + '\t%s.Append(d_%s...)' % (diags_expr, sn),
            indent + '\t%s = mv2_%s' % (target, sn),
            indent + '} else {',
            indent + '\t%s = %s' % (target, _typed_null_expr(field)),
            indent + '}',
        ]

    # Unrecognized shape: a typed null of the declared type keeps
    # ObjectValue from rejecting the row.
    return [indent + '%s = %s' % (target, _typed_null_expr(field))]


def _write_merge_list_child(sf, plan_attrs, raw, indent):
    """Statements merging a planned list-of-objects child with the write
    response: known child values are kept, unknown ones resolve from the
    response element at the same position, absent ones become typed
    nulls. Position matching is safe on the write path — the response
    echoes the list just sent."""
    ssn = sf['snake_name']
    spn = sf['pascal_name']
    nested_type = sf['nested_type_name']
    planned = 'planned_%s' % ssn
    resp_items = 'respItems_%s' % ssn
    elems = 'melems_%s' % ssn
    lines = [
        indent + '"%s": func() attr.Value {' % ssn,
        indent + '\t%s, ok := %s["%s"].(types.List)' % (planned, plan_attrs, ssn),
        indent + '\tif !ok || %s.IsNull() || %s.IsUnknown() { return %s }' % (planned, planned, _typed_null_expr(sf)),
        indent + '\t%s, _ := %s["%s"].([]interface{})' % (resp_items, raw, sf['json_name']),
        indent + '\t%s := []attr.Value{}' % elems,
        indent + '\tfor i_%s, pe_%s := range %s.Elements() {' % (ssn, ssn, planned),
        indent + '\t\tpo_%s, ok := pe_%s.(types.Object)' % (ssn, ssn),
        indent + '\t\tif !ok { continue }',
        indent + '\t\tpa_%s := po_%s.Attributes()' % (ssn, ssn),
        indent + '\t\tvar rm_%s map[string]interface{}' % ssn,
        indent + '\t\tif i_%s < len(%s) {' % (ssn, resp_items),
        indent + '\t\t\trm_%s, _ = %s[i_%s].(map[string]interface{})' % (ssn, resp_items, ssn),
        indent + '\t\t}',
        indent + '\t\tma_%s := map[string]attr.Value{' % ssn,
    ]
    for csf in sf['sub_fields']:
        ckeep = 'ck_%s_%s' % (ssn, csf['snake_name'])
        cconv = _scalar_from_api(csf, 'rm_%s' % ssn)
        if cconv:
            lines.append(
                indent + '\t\t\t"%s": func() attr.Value { if %s, ok := pa_%s["%s"]; ok && !%s.IsNull() && !%s.IsUnknown() { return %s }; if _, ok := rm_%s["%s"]; ok { return %s }; return %s }(),' % (
                    csf['snake_name'], ckeep, ssn, csf['snake_name'], ckeep, ckeep, ckeep,
                    ssn, csf['json_name'], cconv, _typed_null_expr(csf)))
        else:
            lines.append(
                indent + '\t\t\t"%s": func() attr.Value { if %s, ok := pa_%s["%s"]; ok && !%s.IsNull() && !%s.IsUnknown() { return %s }; return %s }(),' % (
                    csf['snake_name'], ckeep, ssn, csf['snake_name'], ckeep, ckeep, ckeep,
                    _typed_null_expr(csf)))
    lines += [
        indent + '\t\t}',
        indent + '\t\tmo_%s, d_%s := types.ObjectValue(%sAttrTypes(), ma_%s)' % (ssn, ssn, nested_type, ssn),
        indent + '\t\tdiags.Append(d_%s...)' % ssn,
        indent + '\t\t%s = append(%s, mo_%s)' % (elems, elems, ssn),
        indent + '\t}',
        indent + '\tmlv_%s, d_%s := types.ListValue(types.ObjectType{AttrTypes: %sAttrTypes()}, %s)' % (ssn, ssn, nested_type, elems),
        indent + '\tdiags.Append(d_%s...)' % ssn,
        indent + '\treturn mlv_%s' % ssn,
        indent + '}(),',
    ]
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
    elif t in ('list_nested', 'single_nested', 'map_string', 'list_string',
               'list_int64', 'list_bool', 'json_object'):
        return _populate_stmts(field, source_var, 'data.%s' % pn, '')
    return []


def _typed_attr_lines(sub_fields, map_var, indent):
    """Lines building a map[string]attr.Value from an API map, one entry
    per sub-field, keyed by the Terraform attribute name and converted from
    the API name. Absent fields become typed nulls (the FromAPI converters
    return them for nil)."""
    lines = []
    for sf in sub_fields:
        st = sf['tf_attr_type']
        conv = {
            'string': 'StringFromAPI(%s["%s"])' % (map_var, sf['json_name']),
            'int64': 'Int64FromAPI(%s["%s"])' % (map_var, sf['json_name']),
            'bool': 'BoolFromAPI(%s["%s"])' % (map_var, sf['json_name']),
            'float64': 'Float64FromAPI(%s["%s"])' % (map_var, sf['json_name']),
        }.get(st)
        if conv:
            lines.append(indent + '"%s": %s,' % (sf['snake_name'], conv))
        else:
            # Complex nested-in-nested values are not converted; the
            # attribute stays a typed null.
            lines.append(indent + '"%s": types.StringNull(),' % sf['snake_name'])
    return lines


def _populate_list_nested(field, source_var):
    """Populate a list-of-objects attribute as typed values: raw Go maps
    are rejected by terraform-plugin-framework as object values, so each
    item is converted field-by-field and assembled with the direct
    ListValue/ObjectValue constructors. An empty result is a known empty
    list, not a null one."""
    sn = field['snake_name']
    pn = field['pascal_name']
    jn = field['json_name']
    nested_type = field['nested_type_name']
    m = 'm_%s' % sn
    attrs = 'attrs_%s' % sn
    elems = 'elems_%s' % sn
    lines = [
        'if rawItems_%s, ok := %s["%s"].([]interface{}); ok && rawItems_%s != nil {' % (sn, source_var, jn, sn),
        '\t%s := []attr.Value{}' % elems,
        '\tfor _, raw_%s := range rawItems_%s {' % (sn, sn),
        '\t\t%s, _ := raw_%s.(map[string]interface{})' % (m, sn),
        '\t\tif %s == nil { %s = map[string]interface{}{} }' % (m, m),
        '\t\t%s := map[string]attr.Value{' % attrs,
    ]
    lines += _typed_attr_lines(field['sub_fields'], m, '\t\t\t')
    lines += ['\t\t}',
    ] + [
        '\t\tobj_%s, d_%s := types.ObjectValue(%sAttrTypes(), %s)' % (sn, sn, nested_type, attrs),
        '\t\tdiags.Append(d_%s...)' % sn,
        '\t\t%s = append(%s, obj_%s)' % (elems, elems, sn),
        '\t}',
        '\tlv_%s, d_%s := types.ListValue(types.ObjectType{AttrTypes: %sAttrTypes()}, %s)' % (sn, sn, nested_type, elems),
        '\tdiags.Append(d_%s...)' % sn,
        '\tdata.%s = lv_%s' % (pn, sn),
        '} else {',
        '\tdata.%s = types.ListNull(types.ObjectType{AttrTypes: %sAttrTypes()})' % (pn, nested_type),
        '}',
    ]
    return lines


def _populate_single_nested(field, source_var):
    sn = field['snake_name']
    pn = field['pascal_name']
    jn = field['json_name']
    nested_type = field['nested_type_name']
    attrs = 'attrs_%s' % sn
    lines = [
        'if rawObj_%s, ok := %s["%s"].(map[string]interface{}); ok {' % (sn, source_var, jn),
        '\t%s := map[string]attr.Value{' % attrs,
    ]
    lines += _typed_attr_lines(field['sub_fields'], 'rawObj_%s' % sn, '\t\t')
    lines += ['\t}',
    ] + [
        '\tov_%s, d_%s := types.ObjectValue(%sAttrTypes(), %s)' % (sn, sn, nested_type, attrs),
        '\tdiags.Append(d_%s...)' % sn,
        '\tdata.%s = ov_%s' % (pn, sn),
        '} else {',
        '\tdata.%s = types.ObjectNull(%sAttrTypes())' % (pn, nested_type),
        '}',
    ]
    return lines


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


def _body_attr_lines(sub_fields, attrs_var, m_var, indent):
    """Lines serializing one Terraform object's attributes into an
    API-shaped map, keyed by the API field name. Unknown or null values are
    omitted (the API treats absent keys as unset)."""
    lines = []
    for sf in sub_fields:
        st = sf['tf_attr_type']
        v = 'v_%s' % sf['snake_name']
        if st in ('string', 'int64', 'bool', 'float64'):
            getter = {'string': 'types.String', 'int64': 'types.Int64',
                      'bool': 'types.Bool', 'float64': 'types.Float64'}[st]
            val_method = {'types.String': 'ValueString', 'types.Int64': 'ValueInt64',
                          'types.Bool': 'ValueBool', 'types.Float64': 'ValueFloat64'}[getter]
            lines.append(
                '%sif %s, ok := %s["%s"].(%s); ok && !%s.IsNull() && !%s.IsUnknown() { %s["%s"] = %s.%s() }' % (
                    indent, v, attrs_var, sf['snake_name'], getter, v, v,
                    m_var, sf['json_name'], v, val_method))
        elif st in ('list_string', 'list_int64', 'list_bool'):
            # Serialize collection children, including empty ones: the API
            # treats an omitted field as unchanged and an empty list as a
            # clear, so a configured empty list must be sent.
            elem_getter = {'list_string': 'types.String', 'list_int64': 'types.Int64',
                           'list_bool': 'types.Bool'}[st]
            val_method = {'types.String': 'ValueString', 'types.Int64': 'ValueInt64',
                          'types.Bool': 'ValueBool'}[elem_getter]
            go_elem = {'list_string': 'string', 'list_int64': 'int64', 'list_bool': 'bool'}[st]
            l = 'l_%s' % sf['snake_name']
            sl = 'sl_%s' % sf['snake_name']
            lines += [
                '%sif %s, ok := %s["%s"].(types.List); ok && !%s.IsNull() && !%s.IsUnknown() {' % (
                    indent, l, attrs_var, sf['snake_name'], l, l),
                '%s\t%s := []%s{}' % (indent, sl, go_elem),
                '%s\tfor _, e_%s := range %s.Elements() {' % (indent, sf['snake_name'], l),
                '%s\t\tif ev_%s, ok := e_%s.(%s); ok { %s = append(%s, ev_%s.%s()) }' % (
                    indent, sf['snake_name'], sf['snake_name'], elem_getter, sl, sl, sf['snake_name'], val_method),
                '%s\t}' % indent,
                '%s\t%s["%s"] = %s' % (indent, m_var, sf['json_name'], sl),
                '%s}' % indent,
            ]
        elif st == 'single_nested':
            o = 'o_%s' % sf['snake_name']
            oattrs = 'oattrs_%s' % sf['snake_name']
            om = 'om_%s' % sf['snake_name']
            lines += [
                '%sif %s, ok := %s["%s"].(types.Object); ok && !%s.IsNull() && !%s.IsUnknown() {' % (
                    indent, o, attrs_var, sf['snake_name'], o, o),
                '%s\t%s := %s.Attributes()' % (indent, oattrs, o),
                '%s\t%s := map[string]interface{}{}' % (indent, om),
            ]
            lines += _body_attr_lines(sf['sub_fields'], oattrs, om, indent + '\t')
            lines += [
                '%s\t%s["%s"] = %s' % (indent, m_var, sf['json_name'], om),
                '%s}' % indent,
            ]
        elif st == 'list_nested':
            l = 'l_%s' % sf['snake_name']
            e = 'e_%s' % sf['snake_name']
            eattrs = 'eattrs_%s' % sf['snake_name']
            em = 'em_%s' % sf['snake_name']
            litems = 'litems_%s' % sf['snake_name']
            lines += [
                '%sif %s, ok := %s["%s"].(types.List); ok && !%s.IsNull() && !%s.IsUnknown() {' % (
                    indent, l, attrs_var, sf['snake_name'], l, l),
                '%s\t%s := []interface{}{}' % (indent, litems),
                '%s\tfor _, %s := range %s.Elements() {' % (indent, e, l),
                '%s\t\t%s, ok := %s.(types.Object)' % (indent, eattrs, e),
                '%s\t\tif !ok { continue }' % indent,
                '%s\t\t%s := %s.Attributes()' % (indent, eattrs.replace('eattrs_', 'ea_'), eattrs),
                '%s\t\t%s := map[string]interface{}{}' % (indent, em),
            ]
            lines += _body_attr_lines(sf['sub_fields'], eattrs.replace('eattrs_', 'ea_'), em, indent + '\t\t')
            lines += [
                '%s\t\t%s = append(%s, %s)' % (indent, litems, litems, em),
                '%s\t}' % indent,
                '%s\t%s["%s"] = %s' % (indent, m_var, sf['json_name'], litems),
                '%s}' % indent,
            ]
        elif st == 'json_object':
            v = 'v_%s' % sf['snake_name']
            lines.append(
                '%sif %s, ok := %s["%s"].(types.String); ok && !%s.IsNull() && !%s.IsUnknown() {' % (
                    indent, v, attrs_var, sf['snake_name'], v, v))
            lines.append(
                '%s\tvar jm_%s map[string]interface{}' % (indent, sf['snake_name']))
            lines.append(
                '%s\tif err := json.Unmarshal([]byte(%s.ValueString()), &jm_%s); err != nil {' % (
                    indent, v, sf['snake_name']))
            lines.append(
                '%s\t\tresp.Diagnostics.AddError("Invalid JSON in %s", err.Error())' % (
                    indent, sf['snake_name']))
            lines.append('%s\t\treturn' % indent)
            lines.append('%s\t}' % indent)
            lines.append(
                '%s\t%s["%s"] = jm_%s' % (indent, m_var, sf['json_name'], sf['snake_name']))
            lines.append('%s}' % indent)
        elif st == 'map_string':
            mv = 'mv_%s' % sf['snake_name']
            lines += [
                '%sif %s, ok := %s["%s"].(types.Map); ok && !%s.IsNull() && !%s.IsUnknown() {' % (
                    indent, mv, attrs_var, sf['snake_name'], mv, mv),
                '%s\tmm_%s := map[string]string{}' % (indent, sf['snake_name']),
                '%s\tfor k_%s, e_%s := range %s.Elements() {' % (indent, sf['snake_name'], sf['snake_name'], mv),
                '%s\t\tif ev_%s, ok := e_%s.(types.String); ok { mm_%s[k_%s] = ev_%s.ValueString() }' % (
                    indent, sf['snake_name'], sf['snake_name'], sf['snake_name'], sf['snake_name'], sf['snake_name']),
                '%s\t}' % indent,
                '%s\t%s["%s"] = mm_%s' % (indent, m_var, sf['json_name'], sf['snake_name']),
                '%s}' % indent,
            ]
    return lines


def _serialize_object_element(sub_fields, elem_var, m_var, indent):
    """Lines converting one framework object element into an API map."""
    attrs_var = 'attrs_of_' + m_var
    return (
        [indent + '%s, ok := %s.(types.Object)' % (attrs_var, elem_var),
         indent + 'if !ok { continue }',
         indent + '%s := %s.Attributes()' % (attrs_var.replace('attrs_of_', 'attrs_'), attrs_var),
         indent + '%s := map[string]interface{}{}' % m_var]
        + _body_attr_lines(sub_fields, attrs_var.replace('attrs_of_', 'attrs_'), m_var, indent))


def _has_json_object(fields):
    """Whether any field (recursively) uses the JSON-text representation."""
    for f in fields:
        if f['tf_attr_type'] == 'json_object':
            return True
        if _has_json_object(f.get('sub_fields') or []):
            return True
    return False


def go_build_body_field(field):
    t = field['tf_attr_type']
    sn = field['snake_name']
    pn = field['pascal_name']
    jn = field['json_name']

    if t == 'json_object':
        return ['if !data.%s.IsNull() && !data.%s.IsUnknown() {' % (pn, pn),
                '\tvar m_%s map[string]interface{}' % sn,
                '\tif err := json.Unmarshal([]byte(data.%s.ValueString()), &m_%s); err != nil {' % (pn, sn),
                '\t\tresp.Diagnostics.AddError("Invalid JSON in %s", err.Error())' % sn,
                '\t\treturn',
                '\t}',
                '\tbody["%s"] = m_%s' % (jn, sn), '}']

    if t in ('string', 'int64', 'bool', 'float64'):
        val_method = {'string': 'ValueString', 'int64': 'ValueInt64', 'bool': 'ValueBool', 'float64': 'ValueFloat64'}[t]
        return ['if !data.%s.IsNull() && !data.%s.IsUnknown() {' % (pn, pn),
                '\tbody["%s"] = data.%s.%s()' % (jn, pn, val_method), '}']
    elif t == 'map_string':
        return ['if !data.%s.IsNull() && !data.%s.IsUnknown() {' % (pn, pn),
                '\tvar m_%s map[string]string' % sn,
                '\td_%s := data.%s.ElementsAs(ctx, &m_%s, false)' % (sn, pn, sn),
                '\tresp.Diagnostics.Append(d_%s...)' % sn,
                '\tif resp.Diagnostics.HasError() { return }',
                '\tbody["%s"] = m_%s' % (jn, sn), '}']
    elif t in ('list_string', 'list_int64', 'list_bool'):
        go_elem = {'list_string': 'string', 'list_int64': 'int64', 'list_bool': 'bool'}[t]
        return ['if !data.%s.IsNull() && !data.%s.IsUnknown() {' % (pn, pn),
                '\tvar sl_%s []%s' % (sn, go_elem),
                '\td_%s := data.%s.ElementsAs(ctx, &sl_%s, false)' % (sn, pn, sn),
                '\tresp.Diagnostics.Append(d_%s...)' % sn,
                '\tif resp.Diagnostics.HasError() { return }',
                '\tbody["%s"] = sl_%s' % (jn, sn), '}']
    elif t == 'list_nested':
        # ElementsAs cannot convert framework objects into Go maps; each
        # element is serialized field-by-field with its API name.
        elem = 'elem_%s' % sn
        m = 'm_%s' % sn
        items = 'items_%s' % sn
        lines = ['if !data.%s.IsNull() && !data.%s.IsUnknown() {' % (pn, pn),
                 '\t%s := []interface{}{}' % items,
                 '\tfor _, %s := range data.%s.Elements() {' % (elem, pn)]
        lines += _serialize_object_element(field['sub_fields'], elem, m, '\t\t')
        lines += ['\t\t%s = append(%s, %s)' % (items, items, m),
                 '\t}',
                 '\tbody["%s"] = %s' % (jn, items), '}']
        return lines
    elif t == 'single_nested':
        m = 'm_%s' % sn
        attrs = 'attrs_%s' % m
        lines = [
            'if !data.%s.IsNull() && !data.%s.IsUnknown() {' % (pn, pn),
        ]
        attr_lines = _body_attr_lines(field['sub_fields'], attrs, m, '\t\t')
        if attr_lines:
            # The model field is a concrete types.Object; its attributes
            # are keyed by the Terraform names.
            lines.append('\t%s := data.%s.Attributes()' % (attrs, pn))
        lines.append('\t%s := map[string]interface{}{}' % m)
        lines += attr_lines
        lines += [
            '\tbody["%s"] = %s' % (jn, m),
            '}',
        ]
        return lines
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


def path_param_attr_names(path, id_param):
    """Map each path placeholder to its model attribute name.

    The resource's own identity placeholder maps to ``id``. A placeholder
    literally named ``{id}`` that is NOT the identity addresses the parent
    (the tray in ``/tray/{id}/health-report/{source}``): it is renamed
    after the preceding path segment (``tray_id``) so it cannot collide
    with the computed identity. Other placeholders keep their snake names.
    """
    names = {}
    segments = [seg for seg in path.split('/') if seg]
    param_positions = [i for i, seg in enumerate(segments) if seg.startswith('{')]
    for pos, match in zip(param_positions, _PATH_PARAM_RE.findall(path)):
        if match == 'org':
            continue
        if id_param and match == id_param:
            names[match] = 'id'
        elif match == 'id':
            # Parent reference named {id}: rename after the preceding
            # non-placeholder segment when available.
            prev = next((segments[j] for j in range(pos - 1, -1, -1)
                         if not segments[j].startswith('{')), None)
            names[match] = (camel_to_snake(prev) + '_id') if prev else 'parent_id'
        else:
            names[match] = safe_tf_name(camel_to_snake(match))
    return names


def go_path_params(item_path, resource_info, source_var='data'):
    """Path parameter map literal. ``source_var`` selects the model the
    values are read from: plan data for Create, prior state for Update
    (where the plan's computed id can still be unknown)."""
    id_param = resource_info.get('id_param')
    params = []
    if item_path:
        attr_names = path_param_attr_names(item_path, id_param)
        for match in _PATH_PARAM_RE.findall(item_path):
            if match == 'org':
                continue
            attr = attr_names[match]
            if attr == 'id':
                params.append('"%s": %s.Id.ValueString()' % (match, source_var))
            else:
                params.append('"%s": %s.%s.ValueString()' % (match, source_var, snake_to_pascal(attr)))
    return 'map[string]string{%s}' % ', '.join(params) if params else 'map[string]string{}'


# ---------------------------------------------------------------------------
# Resource file generation
# ---------------------------------------------------------------------------

def _delete_query_assignment(qname, field):
    """One queryParams.Set for a DELETE query parameter.

    Query values are strings on the wire. A non-string attribute has to be
    formatted; calling ValueString on a bool or number does not compile.
    """
    pn = field['pascal_name']
    present = '!data.%s.IsNull() && !data.%s.IsUnknown()' % (pn, pn)
    kind = field['tf_attr_type']
    if kind == 'bool':
        expr = 'strconv.FormatBool(data.%s.ValueBool())' % pn
    elif kind == 'int64':
        expr = 'strconv.FormatInt(data.%s.ValueInt64(), 10)' % pn
    elif kind == 'float64':
        expr = "strconv.FormatFloat(data.%s.ValueFloat64(), 'f', -1, 64)" % pn
    else:
        present += ' && data.%s.ValueString() != ""' % pn
        expr = 'data.%s.ValueString()' % pn
    return 'if %s { queryParams.Set("%s", %s) }' % (present, qname, expr)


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
    item_path_is_delete_only = item_path_early and not resource_info.get('has_get_by_id')
    if not resource_info.get('has_update') and resource_info.get('has_create') \
            and resource_info.get('create_method') == 'PUT' \
            and (not item_path_early or item_path_is_delete_only):
        # The collection PUT is an upsert: a singleton (no item path) or a
        # resource whose item route only serves DELETE (machine health
        # reports) updates in place through it. Without this, any change
        # plans a replacement that could lose the old report if the new
        # PUT fails.
        update_schema = resource_info.get('create_schema')
        resource_info = dict(resource_info, has_update=True, update_schema=update_schema, update_method='PUT')
        collection_put_update = True
    else:
        collection_put_update = False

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
    # update, and delete through their collection path. A DELETE-only item
    # route (machine health reports) keeps the item path for Delete but
    # updates through the collection PUT.
    effective_item_path = item_path or collection_path
    effective_update_path = collection_path if collection_put_update else effective_item_path
    id_param = resource_info.get('id_param') or 'id'
    no_create = overrides.get('no_create', False)
    has_update = resource_info.get('has_update', False)
    has_delete = resource_info.get('has_delete', False)
    version_field = overrides.get('version_field')
    # The HTTP verbs come from the spec: collection PUT is an upsert create
    # and some resources update with PUT instead of PATCH.
    create_verb = {'POST': 'Post', 'PUT': 'Put'}.get(resource_info.get('create_method', 'POST'), 'Post')
    update_verb = {'PATCH': 'Patch', 'PUT': 'Put'}.get(resource_info.get('update_method', 'PATCH'), 'Patch')
    # Read-route query parameters (tuples; field synthesis happens later,
    # after the model fields are known): the item GET's own parameters when
    # one exists, otherwise the collection list's.
    read_query_params = []
    if resource_info.get('has_get_by_id'):
        route_params = resource_info.get('item_query_params', [])
    else:
        route_params = resource_info.get('list_query_params', [])
    param_by_name = {}
    for param in route_params:
        qname = param.get('name', '')
        sname = safe_tf_name(camel_to_snake(qname))
        if sname == 'id':
            continue
        read_query_params.append((qname, sname, bool(param.get('required'))))
        param_by_name[(qname, sname)] = param

    scope_fields_list = overrides.get('scope_fields', [])
    import_scope = list(scope_fields_list)
    for qname, sname, required in read_query_params:
        if required and sname not in import_scope and sname != 'id':
            import_scope.append(sname)
    # Path placeholders address the resource (a singleton's GET needs its
    # site in the path); they are Required attributes, so an import that
    # omits them cannot refresh.
    for pp in sorted(path_params):
        if pp not in import_scope and pp != 'id':
            import_scope.append(pp)

    response_props = (resource_info.get('response_schema') or {}).get('properties', {})
    # Per-resource override for responses whose identity is neither `id`
    # nor the path placeholder: measured-boot approvals are identified by
    # approvalId (the DELETE-path placeholder names a different ID).
    identity_field = overrides.get('identity_field') or (
        'id' if 'id' in response_props else (id_param or 'id'))
    if identity_field in response_props:
        id_assign = 'data.Id = StringFromAPI(result["%s"])' % identity_field
        update_id_assign = id_assign
    elif import_scope:
        # Scope-addressed singleton (no identity in the API response): a
        # stable ID derived from the scope. Create builds it from the
        # configured scope (an unknown ID would fail apply after the API
        # saved the configuration); Update retains the prior state ID (the
        # plan's computed ID can be unknown).
        scope_exprs = 'strings.Join([]string{%s}, "/")' % ', '.join(
            'data.%s.ValueString()' % snake_to_pascal(sf) for sf in import_scope)
        id_assign = 'data.Id = types.StringValue(%s)' % scope_exprs
        update_id_assign = 'data.Id = state.Id'
    else:
        # No identity and no scope; keep `result` referenced so the
        # assignment still compiles.
        id_assign = '_ = result // no identity field in API responses'
        update_id_assign = id_assign

    schema_attrs_lines = [
        '// id is always computed',
        '"id": schema.StringAttribute{Computed: true, Description: "The resource ID."},',
    ]
    field_snake_names = {f['snake_name'] for f in fields}

    def _synth_field(snake, pascal, json_name, description, required=False):
        """Append a synthesized attribute once: later passes (scope,
        delete-query, read-query, delete-body) must reuse it, not duplicate
        the struct field and schema key."""
        if snake in field_snake_names or snake == 'id':
            return
        field_snake_names.add(snake)
        fields.append({
                'snake_name': snake, 'pascal_name': pascal, 'json_name': json_name,
                'go_type': 'types.String', 'tf_attr_type': 'string', 'required': required,
                'read_only': False, 'sensitive': False,
                'description': description,
                'enum': None, 'sub_fields': [], 'nested_type_name': None, 'element_go_type': None,
                'in_create': False, 'in_update': False, 'in_response': False,
            })

    for pp in sorted(path_params):
        pp = safe_tf_name(pp)
        _synth_field(pp, snake_to_pascal(pp), pp, 'Path parameter: %s.' % pp)

    # DELETE endpoints can require query parameters (e.g. measured-boot
    # approvals need siteId and selector). The analyzer collects them; make
    # each one an Optional attribute when no request/response field already
    # carries it, so destroy can send it.
    delete_query_params = []
    for param in resource_info.get('delete_query_params', []):
        qname = param.get('name', '')
        sname = safe_tf_name(camel_to_snake(qname))
        delete_query_params.append((qname, sname))
        # A field already carried by the request body keeps that type. A
        # DELETE-only parameter takes its type from the query schema.
        if sname in field_snake_names or sname == 'id':
            continue
        prop = dict(param.get('schema') or {'type': 'string'})
        if not prop.get('description'):
            prop['description'] = param.get('description') or ('Delete parameter: %s.' % sname)
        field_snake_names.add(sname)
        fields.append(analyze_field(qname, prop, spec, resource_pascal, []))
        fields[-1].update({'in_create': False, 'in_update': False, 'in_response': False, 'required': False})

    # DELETE-only body fields (instance destroy carries
    # machineHealthIssue/isRepairTenant) must be configurable: merge them
    # into the model as plain Optional attributes, excluded from create and
    # update bodies.
    for bname in overrides.get('delete_body_fields', []):
        if bname in field_snake_names or bname == 'id':
            continue
        delete_schema_props = (resource_info.get('delete_schema') or {}).get('properties', {})
        api_name = next((k for k in delete_schema_props if camel_to_snake(k) == bname), bname)
        prop = delete_schema_props.get(api_name, {'type': 'string'})
        field_snake_names.add(bname)
        fields.append(analyze_field(api_name, prop, spec, resource_pascal, []))
        fields[-1].update({'in_create': False, 'in_update': False, 'in_response': False})
        _ = True  # registration via field_snake_names above (typed fields)

    # Read-route query parameters (e.g. the domain/dns and task/rule item
    # GETs need siteId) are forwarded from state; synthesize an attribute
    # when no field carries one, Required when the API rejects the read
    # without it.
    for qname, sname, required in read_query_params:
        _synth_field(sname, snake_to_pascal(sname), qname,
                     param_by_name.get((qname, sname), {}).get('description')
                     or ('Read parameter: %s.' % sname),
                     required=required)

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
            # Computed only when the API returns the field: a request-only
            # field (no provider default, absent from responses) planned as
            # unknown would stay unknown in state and fail apply after the
            # API already saved the change.
            computed = bool(f.get('in_response'))
            schema_attrs_lines.extend(go_schema_attribute(f, required=False, optional=True, computed=computed, requires_replace=requires_replace))

    struct_fields_lines = ['\tId types.String `tfsdk:"id"`']
    for f in fields:
        if f['snake_name'] != 'id':
            struct_fields_lines.append(go_struct_field(f))

    nested_struct_lines = go_nested_structs(fields)

    create_body_lines = [l for f in fields if f['snake_name'] in create_field_names and not f['read_only'] for l in go_build_body_field(f)]
    update_body_lines = []
    # Action fields the API treats as one-shot operations per request
    # (tenant-identity signing-key rotation) must not ride along on
    # unrelated updates: every PUT carrying them triggers a new rotation.
    update_exclude_fields = set(overrides.get('update_exclude_fields', []))
    # A value newly set or changed on update is rejected — saving it while
    # the PUT omits it would report an unapplied rotation as successful.
    update_reject_lines = []
    for f in fields:
        if f['snake_name'] not in update_exclude_fields:
            continue
        pn = f['pascal_name']
        update_reject_lines.append(
            'if !data.%s.IsNull() && !data.%s.IsUnknown() && data.%s != state.%s {'
            % (pn, pn, pn, pn))
        update_reject_lines.append(
            '\tresp.Diagnostics.AddError("Unsupported update",'
            ' "%s is a one-shot operation applied at creation; remove or revert it to update this resource.")' % pn)
        update_reject_lines.append('\treturn')
        update_reject_lines.append('}')
    if version_field:
        update_body_lines += ['body["%s"] = data.%s.ValueString()' % (version_field, snake_to_pascal(version_field))]
    for f in fields:
        if not f.get('update_required') or f['snake_name'] == version_field:
            continue
        # Concurrency token: serialize the prior state value (the plan's
        # computed value can be unknown).
        val_method = {'string': 'ValueString', 'int64': 'ValueInt64',
                      'bool': 'ValueBool', 'float64': 'ValueFloat64'}.get(f['tf_attr_type'], 'ValueString')
        update_body_lines.append('body["%s"] = state.%s.%s()' % (
            f['json_name'], f['pascal_name'], val_method))
    def _update_body_for(f):
        lines = go_build_body_field(f)
        if collection_put_update and f['tf_attr_type'] in ('string', 'int64', 'bool', 'float64'):
            # An upsert PUT must not drop a field whose plan value is
            # unknown (the API would apply its default — resuming token
            # issuance on a paused tenant identity): reuse the prior state
            # value, still honoring an explicit configuration.
            val_method = {'string': 'ValueString', 'int64': 'ValueInt64',
                          'bool': 'ValueBool', 'float64': 'ValueFloat64'}[f['tf_attr_type']]
            jn, pn = f['json_name'], f['pascal_name']
            return ['if !data.%s.IsNull() && !data.%s.IsUnknown() {' % (pn, pn),
                    '\tbody["%s"] = data.%s.%s()' % (jn, pn, val_method),
                    '} else if !state.%s.IsNull() {' % pn,
                    '\tbody["%s"] = state.%s.%s()' % (jn, pn, val_method),
                    '}']
        return lines

    update_body_lines += [l for f in fields if f['snake_name'] in update_field_names and not f['read_only'] and f['snake_name'] != version_field and f['snake_name'] not in update_exclude_fields and not f.get('update_required') for l in _update_body_for(f)]
    # Fields the API canonicalizes (e.g. the vpc-prefix CIDR: an expanded
    # IPv6 spelling is reserved and returned canonical) keep a known prior
    # value — overwriting a configured spelling with a different one fails
    # apply as an inconsistent result. An unknown prior value (automatic
    # allocation: prefix_length without prefix) still populates, or Create
    # would leave the field unknown and fail.
    preserve_fields = set(overrides.get('preserve_fields', []))
    populate_lines = []      # Read: full population, so drift is reported.
    write_populate_lines = []  # Create/Update: fill only unknown values.
    for f in fields:
        if f['snake_name'] == 'id' or not f.get('in_response'):
            continue
        group = go_populate_model_field(f)
        guarded = (f['snake_name'] in preserve_fields)
        if guarded:
            populate_lines.append(
                'if data.%s.IsNull() || data.%s.IsUnknown() {' % (f['pascal_name'], f['pascal_name']))
            populate_lines += ['\t' + l for l in group]
            populate_lines.append('}')
        else:
            populate_lines += group
        # A mutation response can be partial (a create returning only the
        # id): overwriting a known planned value with a missing response
        # key fails apply as inconsistent after the API already saved the
        # change. Fill only what the plan does not know. Nested objects
        # resolve at the child level instead: a known object with unknown
        # computed children (an explicit empty override block) must have
        # its children resolved from the response or typed nulls, or the
        # saved state still contains unknowns and Terraform rejects it.
        if f['tf_attr_type'] == 'single_nested':
            # Merge: a write response can redact configured children (a
            # client secret comes back as a hash). Known planned children
            # are preserved; unknown ones resolve from the response or a
            # typed null.
            pn = f['pascal_name']
            sn = f['snake_name']
            plan_attrs = 'planAttrs_%s' % sn
            attrs = 'mattrs_%s' % sn
            raw = 'mraw_%s' % sn
            nested_type = f['nested_type_name']
            write_populate_lines.append(
                'if data.%s.IsNull() || data.%s.IsUnknown() {' % (pn, pn))
            write_populate_lines += ['\t' + l for l in group]
            write_populate_lines.append('} else {')
            write_populate_lines.append(
                '\t%s, _ := %s["%s"].(map[string]interface{})' % (raw, 'result', f['json_name']))
            write_populate_lines.append('\t%s := data.%s.Attributes()' % (plan_attrs, pn))
            write_populate_lines.append('\t%s := map[string]attr.Value{' % attrs)
            for sf in f['sub_fields']:
                keep = '%s_keep_%s' % (sn, sf['snake_name'])
                # Known planned children are preserved; unknown ones
                # resolve from the write response when it carries a value,
                # else a typed null.
                resp_conv = _scalar_from_api(sf, raw)
                if resp_conv:
                    write_populate_lines.append(
                        '\t\t"%s": func() attr.Value { if %s, ok := %s["%s"]; ok && !%s.IsNull() && !%s.IsUnknown() { return %s }; if _, ok := %s["%s"]; ok { return %s }; return %s }(),' % (
                            sf['snake_name'], keep, plan_attrs, sf['snake_name'], keep, keep, keep,
                            raw, sf['json_name'], resp_conv, _typed_null_expr(sf)))
                elif sf['tf_attr_type'] == 'list_nested':
                    # A known planned list still has unknown children inside
                    # its elements (a configured step with an omitted
                    # timeout): rebuild element-wise, keeping known child
                    # values and resolving unknown ones from the response
                    # element at the same position (safe on the write path
                    # — the response echoes the list just sent).
                    write_populate_lines += _write_merge_list_child(
                        sf, plan_attrs, raw, '\t\t')
                else:
                    write_populate_lines.append(
                        '\t\t"%s": func() attr.Value { if %s, ok := %s["%s"]; ok && !%s.IsNull() && !%s.IsUnknown() { return %s }; return %s }(),' % (
                            sf['snake_name'], keep, plan_attrs, sf['snake_name'], keep, keep, keep,
                            _typed_null_expr(sf)))
            write_populate_lines.append('\t}')
            write_populate_lines.append(
                '\tov_%s, d_%s := types.ObjectValue(%sAttrTypes(), %s)' % (sn, sn, nested_type, attrs))
            write_populate_lines.append('\tdiags.Append(d_%s...)' % sn)
            write_populate_lines.append('\tdata.%s = ov_%s' % (pn, sn))
            write_populate_lines.append('\t_ = %s' % raw)
            write_populate_lines.append('}')
        elif f['tf_attr_type'] == 'list_nested':
            if not any(sf.get('sensitive') for sf in f['sub_fields']):
                write_populate_lines += group
            else:
                # Sensitive children inside list elements (an iPXE
                # artifact authToken the response redacts): merge each
                # response element into the planned element at the same
                # position — the response echoes the list just sent, so
                # position matching is safe on the write path — preserving
                # known configured values.
                pn = f['pascal_name']
                sn = f['snake_name']
                nested_type = f['nested_type_name']
                elems = 'welems_%s' % sn
                helper = 'elemAt_%s' % sn
                write_populate_lines.append(
                    '%s := func(i int, name string) attr.Value {' % helper)
                write_populate_lines.append(
                    '\tels_%s := data.%s.Elements()' % (sn, pn))
                write_populate_lines.append(
                    '\tif i < 0 || i >= len(els_%s) { return nil }' % sn)
                write_populate_lines.append(
                    '\to_%s, ok := els_%s[i].(types.Object)' % (sn, sn))
                write_populate_lines.append('\tif !ok { return nil }')
                write_populate_lines.append('\treturn o_%s.Attributes()[name]' % sn)
                write_populate_lines.append('}')
                write_populate_lines.append(
                    'if rawItems_%s, ok := result["%s"].([]interface{}); ok && rawItems_%s != nil {' % (sn, f['json_name'], sn))
                write_populate_lines.append('\t%s := []attr.Value{}' % elems)
                write_populate_lines.append(
                    '\tfor i_%s, raw_%s := range rawItems_%s {' % (sn, sn, sn))
                write_populate_lines.append(
                    '\t\tm_%s, _ := raw_%s.(map[string]interface{})' % (sn, sn))
                write_populate_lines.append(
                    '\t\tif m_%s == nil { m_%s = map[string]interface{}{} }' % (sn, sn))
                write_populate_lines.append(
                    '\t\twattrs_%s := map[string]attr.Value{' % sn)
                for sf in f['sub_fields']:
                    if sf.get('sensitive'):
                        keep = 'wkeep_%s' % sf['snake_name']
                        write_populate_lines.append(
                            '\t\t\t"%s": func() attr.Value { if %s := %s(i_%s, "%s"); %s != nil && !%s.IsNull() && !%s.IsUnknown() { return %s }; return %s }(),' % (
                                sf['snake_name'], keep, helper, sn, sf['snake_name'],
                                keep, keep, keep, keep, _typed_null_expr(sf)))
                    else:
                        # Map-literal entries: the conversion is an
                        # expression, not a statement.
                        conv = _scalar_from_api(sf, 'm_%s' % sn)
                        if conv:
                            write_populate_lines.append(
                                '\t\t\t"%s": %s,' % (sf['snake_name'], conv))
                        else:
                            write_populate_lines.append(
                                '\t\t\t"%s": %s,' % (sf['snake_name'], _typed_null_expr(sf)))
                write_populate_lines.append('\t\t}')
                write_populate_lines.append(
                    '\t\twobj_%s, d_%s := types.ObjectValue(%sAttrTypes(), wattrs_%s)' % (sn, sn, nested_type, sn))
                write_populate_lines.append('\t\tdiags.Append(d_%s...)' % sn)
                write_populate_lines.append(
                    '\t\t%s = append(%s, wobj_%s)' % (elems, elems, sn))
                write_populate_lines.append('\t}')
                write_populate_lines.append(
                    '\twlv_%s, d_%s := types.ListValue(types.ObjectType{AttrTypes: %sAttrTypes()}, %s)' % (sn, sn, nested_type, elems))
                write_populate_lines.append('\tdiags.Append(d_%s...)' % sn)
                write_populate_lines.append('\tdata.%s = wlv_%s' % (pn, sn))
                write_populate_lines.append('} else {')
                write_populate_lines.append('\tdata.%s = %s' % (pn, _typed_null_expr(f)))
                write_populate_lines.append('}')
        else:
            write_populate_lines.append(
                'if data.%s.IsNull() || data.%s.IsUnknown() {' % (f['pascal_name'], f['pascal_name']))
            write_populate_lines += ['\t' + l for l in group]
            write_populate_lines.append('}')

    item_path_params = go_path_params(item_path, resource_info)
    collection_path_params = go_path_params(collection_path, resource_info)

    # ImportState: pass ID through; for scoped resources parse composite "scope_id/id"

    # Go rejects unused imports, so the import block is computed per file:
    # attr is needed only when nested AttrTypes() functions are emitted,
    # basetypes only when a single-nested attribute is serialized into a
    # request body, strings only by the composite-ID ImportState, and the
    # planmodifier packages only when an attribute forces replacement.
    # Required read-query scope (e.g. task_rule and domain/dns need siteId
    # on every lookup) joins the path scope in the composite import ID:
    # importing by UUID alone would leave the first Read unable to address
    # the resource.
    fields_by_snake = {f['snake_name']: f for f in fields}
    # The generated model always declares id as a computed string, even
    # when none of the request or response schemas declares an id field.
    fields_by_snake['id'] = {'pascal_name': 'Id', 'tf_attr_type': 'string'}
    literal_query_params = overrides.get('delete_query_literals', {})
    delete_query_needs_strconv = has_delete and any(
        fields_by_snake.get(sname, {}).get('tf_attr_type') in ('bool', 'int64', 'float64')
        for qname, sname in delete_query_params
        if qname not in literal_query_params
    )
    std_imports = ['"context"', '"fmt"', '"net/url"']
    if delete_query_needs_strconv:
        std_imports.append('"strconv"')
    if _has_json_object(fields):
        std_imports.append('"encoding/json"')
    # The JSON-equality comparison (reflect.DeepEqual) runs only for
    # top-level model fields, where prior state is available.
    if any(f['tf_attr_type'] == 'json_object' for f in fields):
        std_imports.append('"reflect"')
    if import_scope:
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
    import_block = '\n\t'.join('\t' + l for l in std_imports) + '\n\n\t' + '\n\t'.join('\t' + l for l in ext_imports)

    schema_attrs = '\n\t\t\t'.join(schema_attrs_lines)
    struct_fields = '\n'.join(struct_fields_lines)
    nested_structs = '\n'.join(nested_struct_lines)
    create_body = '\n\t'.join(create_body_lines) if create_body_lines else '// no create fields'
    update_body = '\n\t'.join(update_body_lines) if update_body_lines else '// no update fields'
    populate = '\n\t'.join(populate_lines + ['_ = diags']) if populate_lines else '_ = diags'
    write_populate = ('\n\t'.join(write_populate_lines + ['_ = diags'])
                      if write_populate_lines else '_ = diags')
    # Unknown plan values after an empty (HTTP 204) success response are
    # resolved from prior state — Terraform rejects unknown values in
    # saved state. Known planned values are kept; the id is handled
    # separately above.
    state_copy = '\n\t\t'.join(
        'if data.%s.IsNull() || data.%s.IsUnknown() { data.%s = state.%s }' % (
            f['pascal_name'], f['pascal_name'], f['pascal_name'], f['pascal_name'])
        for f in fields
        if f['snake_name'] != 'id' and f['snake_name'] not in preserve_fields)

    # A scope-only singleton (no API identity) is imported by its scope
    # alone — the same string Create derives as the ID. Resources with an
    # API identity carry a trailing ID component.
    has_api_identity = identity_field in response_props
    if import_scope:
        n_parts = len(import_scope) + (1 if has_api_identity else 0)
        empty_checks = ' || '.join('parts[%d] == ""' % i for i in range(n_parts))
        # The expected format matches what the parser accepts: scope
        # components plus a trailing id only for resources with an API
        # identity. Split (not SplitN) so extra separators are rejected
        # instead of swallowed into the last component.
        parse_lines = [
            'parts := strings.Split(req.ID, "/")',
            # A wrong-arity ID (e.g. a bare UUID, or a trailing /id on a
            # scope-only import) must be rejected before any SetAttribute
            # call, not panic on a missing component.
            'if len(parts) != %d || %s {' % (n_parts, empty_checks),
            '\tresp.Diagnostics.AddError("Invalid import ID", "Expected \\"%s\\", got: \\""+req.ID+"\\"")' % '/'.join(import_scope + (['id'] if has_api_identity else [])),
            '\treturn',
            '}',
        ]

        for i, sf in enumerate(import_scope):
            parse_lines.append(
                'resp.Diagnostics.Append(resp.State.SetAttribute(ctx, path.Root("%s"), parts[%d])...)' % (sf, i)
            )
        if identity_field in response_props:
            parse_lines.append(
                'resp.Diagnostics.Append(resp.State.SetAttribute(ctx, path.Root("id"), parts[%d])...)' % len(import_scope)
            )
        else:
            # No identity in the API response (e.g. a site's tenant-identity
            # config): the resource is identified by its scope, so the full
            # import string is the stable Terraform ID.
            parse_lines.append(
                'resp.Diagnostics.Append(resp.State.SetAttribute(ctx, path.Root("id"), req.ID)...)'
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
\tapiPath := r.client.ResolvePath("{cpath}", {cpparams})
\tresult, err := r.client.{create_verb}(ctx, apiPath, body)
\tif err != nil {{
\t\tresp.Diagnostics.AddError("Error creating {tag}", err.Error())
\t\treturn
\t}}
\t{id_assign}
\tdiags := &resp.Diagnostics
\t{populate}
\tresp.Diagnostics.Append(resp.State.Set(ctx, &data)...)
}}''', rp=resource_pascal, tag=tag, cpath=collection_path, cpparams=collection_path_params,
            create_verb=create_verb, create_body=create_body, id_assign=id_assign, populate=write_populate)

    # Query parameters the read route requires, forwarded from state.
    read_query_lines = ['queryParams := url.Values{}']
    for qname, sname, _required in read_query_params:
        pn = snake_to_pascal(sname)
        read_query_lines.append(
            'if !data.%s.IsNull() && !data.%s.IsUnknown() && data.%s.ValueString() != "" {'
            ' queryParams.Set("%s", data.%s.ValueString()) }' % (pn, pn, pn, qname, pn))

    # Read strategy: a direct object GET when the API offers one (an item
    # GET route, or a singleton's object-valued collection GET). When the
    # item route only supports DELETE (e.g. measured-boot approvals), a
    # direct GET would 404 and make every approval look deleted — refresh
    # from the collection list and match the stored ID instead.
    read_kind = classify_read(resource_info)
    if read_kind == 'object':
        # Explicitly the collection route: an item path can exist while
        # serving only DELETE.
        object_read_path = collection_path or effective_item_path
        read_fetch = safe_format('''\
\tapiPath := r.client.ResolvePath("{ipath}", {ipparams})
{read_query}
\tresult, err := r.client.Get(ctx, apiPath, queryParams)
\tif err != nil {{
\t\tresp.Diagnostics.AddError("Error reading {tag}", err.Error())
\t\treturn
\t}}
\tif result == nil {{
\t\tresp.State.RemoveResource(ctx)
\t\treturn
\t}}''', ipath=object_read_path, ipparams=go_path_params(object_read_path, resource_info),
            read_query='\n'.join(read_query_lines), tag=tag)
    elif read_kind == 'item':
        read_fetch = safe_format('''\
\tapiPath := r.client.ResolvePath("{ipath}", {ipparams})
{read_query}
\tresult, err := r.client.Get(ctx, apiPath, queryParams)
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
\tapiPath := r.client.ResolvePath("{cpath}", {cpparams})
{read_query}
\titems, err := r.client.List(ctx, apiPath, queryParams)
\tif err != nil {{
\t\tresp.Diagnostics.AddError("Error reading {tag}", err.Error())
\t\treturn
\t}}
\tvar result map[string]interface{{}}
\tfor _, item := range items {{
\t\tif id, ok := item["{identity}"].(string); ok && id == data.Id.ValueString() {{
\t\t\tresult = item
\t\t\tbreak
\t\t}}
\t}}
\tif result == nil {{
\t\tresp.State.RemoveResource(ctx)
\t\treturn
\t}}''', cpath=collection_path or effective_item_path,
            cpparams=go_path_params(collection_path or effective_item_path, resource_info),
            read_query='\n'.join(read_query_lines), identity=identity_field, tag=tag)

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
{update_reject}
\t{update_body}
\tapiPath := r.client.ResolvePath("{ipath}", {ipparams})
\tresult, err := r.client.{update_verb}(ctx, apiPath, body)
\tif err != nil {{
\t\tresp.Diagnostics.AddError("Error updating {tag}", err.Error())
\t\treturn
\t}}
\tif result != nil {{
\t\t{update_id_assign}
\t\tdiags := &resp.Diagnostics
\t\t{populate}
\t}} else {{
\t\t// Empty success response (HTTP 204): the plan can mark computed
\t\t// attributes unknown; Terraform rejects unknown values in state, so
\t\t// every response-only attribute keeps its prior (known) value.
\t\tdata.Id = state.Id
{state_copy}
\t}}
\tresp.Diagnostics.Append(resp.State.Set(ctx, &data)...)
}}''', rp=resource_pascal, tag=tag, ipath=effective_update_path, ipparams=go_path_params(effective_update_path, resource_info, 'state'),
            update_body=update_body, update_verb=update_verb, update_id_assign=update_id_assign,
            state_copy=state_copy, update_reject='\n\t'.join(update_reject_lines),
            populate=write_populate)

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

        # Literal query values for delete routes whose parameter is an
        # enum derived from the identity kind, not the ID itself: the
        # measured-boot selector takes ApprovalId while the stored UUID
        # rides in the DELETE path.
        del_body_lines.append('queryParams := url.Values{}')
        for qname, sname in delete_query_params:
            if qname in literal_query_params:
                del_body_lines.append('queryParams.Set("%s", "%s")' % (qname, literal_query_params[qname]))
            else:
                del_body_lines.append(_delete_query_assignment(qname, fields_by_snake[sname]))
        del_body_lines.append('err := r.client.Delete(ctx, apiPath, %s, queryParams)' % body_expr)

        delete_method = safe_format('''\
func (r *{rp}Resource) Delete(ctx context.Context, req resource.DeleteRequest, resp *resource.DeleteResponse) {{
\tvar data {rp}ResourceModel
\tresp.Diagnostics.Append(req.State.Get(ctx, &data)...)
\tif resp.Diagnostics.HasError() {{
\t\treturn
\t}}
\tapiPath := r.client.ResolvePath("{ipath}", {ipparams})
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
    cursor_list_items = overrides.get('cursor_list_items')
    cursor_fields = []
    if cursor_list_items:
        page_props = resource_info['list_response_schema']['properties']
        items = analyze_field(cursor_list_items, page_props[cursor_list_items], spec, resource_pascal + 'DsPage', [])
        items.update(snake_name='items', pascal_name='Items')
        token = analyze_field('nextPageToken', page_props['nextPageToken'], spec, resource_pascal + 'DsPage', [])
        cursor_fields = [items, token]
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
            if sname == 'id' and has_get and item_path:
                # The id attribute is reserved for the by-ID lookup. A
                # list-valued id filter (the Tray list accepts repeated id
                # query values) is exposed as id_filter instead, sent as
                # repeated id keys on the list route only.
                param_schema = param.get('schema') or {}
                if get_schema_type(param_schema) != 'array':
                    continue
                # Route membership is decided on the original name (id):
                # the rename must not drop the filter from the list route.
                original_sname = sname
                sname = 'id_filter'
                if sname in seen_filter:
                    continue
                if original_sname in list_qnames:
                    list_qnames.add(sname)
                if original_sname in item_qnames:
                    item_qnames.add(sname)
            if sname in seen_filter:
                # Declared by both routes: forwardable to either.
                for ff in filter_fields:
                    if ff['snake_name'] == sname:
                        ff[route_tag] = True
                continue
            seen_filter.add(sname)
            param_schema = param.get('schema') or {}
            # A repeated query key (vpc_peering status accepts several
            # values) needs a list-typed filter whose elements are
            # emitted one key per element.
            is_repeated = (get_schema_type(param_schema) == 'array')
            entry = {
                'snake_name': sname, 'pascal_name': snake_to_pascal(sname),
                'json_name': param.get('name', ''),
                'go_type': 'types.List' if is_repeated else 'types.String',
                'tf_attr_type': 'list_string' if is_repeated else 'string',
                'element_go_type': 'types.StringType' if is_repeated else None,
                # Required route parameters must be configured, like the
                # Ansible backend's required filter entries.
                'required': bool(param.get('required')), 'read_only': False, 'is_query': True,
                'description': param.get('description', 'Filter by %s.' % sname),
                'enum': None, 'sub_fields': [], 'nested_type_name': None,
                'from_list': sname in list_qnames,
                'from_item': sname in item_qnames,
            }
            filter_fields.append(entry)

    # Only a real by-ID lookup reserves the id substitution: on a
    # collection path, a placeholder (the rack in GET /rack/{id}/task, the
    # label key in GET /machine/label/key/{key}/value) addresses the parent
    # and must be its own required input — the returned objects carry their
    # own, different IDs.
    is_item_lookup = bool(has_get and item_path)
    lookup_id_param = resource_info.get('id_param') if is_item_lookup else None
    for path in (collection_path, item_path if is_item_lookup else ''):
        for match, sname in path_param_attr_names(
                path, lookup_id_param if is_item_lookup else None).items():
            if sname == 'id' or sname in seen_filter:
                continue
            seen_filter.add(sname)
            filter_fields.append({
                'snake_name': sname, 'pascal_name': snake_to_pascal(sname), 'json_name': match,
                'go_type': 'types.String', 'tf_attr_type': 'string', 'required': True, 'read_only': False,
                'description': 'Path parameter: %s.' % sname,
                'enum': None, 'sub_fields': [], 'nested_type_name': None, 'element_go_type': None,
            })

    # A response field colliding with a differently-typed filter (the
    # peering is_multi_tenant: list filter input, boolean response) keeps
    # the canonical name (computed, populated from the item response); the
    # filter input is renamed with a _filter suffix so callers can read the
    # value without changing how the list filter is sent.
    response_names = {f['snake_name'] for f in ds_fields}
    for ff in filter_fields:
        # A QUERY filter sharing a name with a response field splits into
        # two attributes: the response keeps the canonical (computed) name
        # so the by-ID read fills it, and the filter input is renamed with
        # a _filter suffix so the read cannot overwrite a configured
        # filter. Path placeholders are addressing inputs, not filters:
        # their response echo carries the same value, so they keep their
        # names.
        if (ff.get('is_query') and ff['snake_name'] in response_names
                and not ff['snake_name'].endswith('_filter')):
            ff['snake_name'] += '_filter'
            ff['pascal_name'] = snake_to_pascal(ff['snake_name'])

    filter_snake_names = {ff['snake_name'] for ff in filter_fields}
    ds_fields_deduped = [f for f in ds_fields if f['snake_name'] not in filter_snake_names]

    # List-capable data sources expose every item through a computed
    # `items` attribute so a list query actually returns its results (the
    # previous code fetched the items and discarded them). Object-shaped
    # collection GETs are single reads, not lists, and get no items.
    items_field = None
    if has_list and not cursor_fields and not list_response_is_object and response_schema.get('properties'):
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
        # With no collection read route, a configuration without id has no
        # read at all: require it. Sources that can list keep id optional
        # (the list branch fills the first match).
        if has_list:
            schema_attrs_lines.append(
                '"id": schema.StringAttribute{Optional: true, Computed: true, Description: "ID of the resource to retrieve."},')
        else:
            # No alternate read route: Required alone (Required together
            # with Optional/Computed is an invalid attribute).
            schema_attrs_lines.append(
                '"id": schema.StringAttribute{Required: true, Description: "ID of the resource to retrieve."},')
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
    # A list-only read populates the item rows, never top-level response
    # fields: exposing them advertised attributes that stay null. Sources
    # with a by-ID or object read keep them.
    populates_top_level = bool((has_get and item_path) or list_response_is_object)
    for f in (ds_fields_deduped if populates_top_level else []):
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
    for f in cursor_fields:
        schema_attrs_lines.extend(go_schema_attribute(f, required=False, optional=False, computed=True))

    seen_fields = set()
    struct_fields_lines = []
    if has_get and item_path:
        struct_fields_lines.append('\tId types.String `tfsdk:"id"`')
        seen_fields.add('id')
    for ff in filter_fields:
        if ff['snake_name'] not in seen_fields:
            seen_fields.add(ff['snake_name'])
            struct_fields_lines.append(go_struct_field(ff))
    for f in (ds_fields_deduped if populates_top_level else []):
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
    struct_fields_lines.extend(go_struct_field(f) for f in cursor_fields)

    # When `items` is present its sub-field tree is the full ds_fields set
    # (a superset of the deduped fields), so emitting from items_field alone
    # covers every AttrTypes function exactly once.
    if items_field is not None:
        nested_struct_lines = go_nested_structs([items_field])
    else:
        nested_struct_lines = go_nested_structs(ds_fields_deduped + cursor_fields)
    # Populate every response field, including ones whose name collides
    # with a list filter (vpc-prefix `status`): the by-ID read must fill
    # the attribute from the item response, while list reads keep the
    # configured filter input. A collision with a different type
    # (vpc-peering is_multi_tenant: string filter, bool response) cannot
    # populate the shared attribute and is skipped.
    filter_types = {ff['snake_name']: ff['tf_attr_type'] for ff in filter_fields}
    # A list-only read populates the item rows, not top-level fields.
    populate_lines = [] if not populates_top_level else [
        l for f in ds_fields
        if f['snake_name'] != 'id'
        and filter_types.get(f['snake_name'], f['tf_attr_type']) == f['tf_attr_type']
        for l in go_populate_model_field(f)]

    item_path_params = go_path_params(item_path, resource_info)
    collection_path_params = go_path_params(collection_path, resource_info)
    schema_attrs = '\n\t\t\t'.join(schema_attrs_lines)
    struct_fields = '\n'.join(struct_fields_lines)
    nested_structs = '\n'.join(nested_struct_lines)
    populate = '\n\t'.join(populate_lines + ['_ = diags']) if populate_lines else '_ = diags; _ = ctx; _ = result'

    # Populates data.Items from a []map[string]interface{} list result as
    # typed values (raw maps are rejected as object values), with a known
    # empty list for zero results.
    if items_field is not None:
        item_type = items_field['nested_type_name']
        ia = [
            'elems_items := []attr.Value{}',
            'for _, it := range items {',
            '\tattrs_items := map[string]attr.Value{}',
        ]
        for sf in items_field['sub_fields']:
            ia += _populate_stmts(sf, 'it', 'attrs_items["%s"]' % sf['snake_name'],
                                  '\t\t', diags_expr='resp.Diagnostics')
        ia += [
            '\tobj_items, d_obj := types.ObjectValue(%sAttrTypes(), attrs_items)' % item_type,
            '\tresp.Diagnostics.Append(d_obj...)',
            '\telems_items = append(elems_items, obj_items)',
            '}',
            'lv_items, d_items := types.ListValue(types.ObjectType{AttrTypes: %sAttrTypes()}, elems_items)' % item_type,
            'resp.Diagnostics.Append(d_items...)',
            'data.Items = lv_items',
        ]
        items_assign = '\n'.join(ia)
    else:
        items_assign = '_ = items'

    # Go rejects unused imports: attr is needed only when nested AttrTypes()
    # functions are emitted; data sources never use path/basetypes/strings.
    std_imports = ['"context"', '"fmt"', '"net/url"']
    if _has_json_object(ds_fields):
        std_imports.append('"encoding/json"')
    # Only the by-ID/object read populates top-level fields; a list-only
    # source never emits the comparison, so reflect would be unused.
    if populates_top_level and any(f['tf_attr_type'] == 'json_object' for f in ds_fields):
        std_imports.append('"reflect"')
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
        lines = []
        for ff in selected:
            p = ff['pascal_name']
            j = ff['json_name']
            if ff['tf_attr_type'] == 'list_string':
                # A repeated query key: one key per element (the API
                # matches multiple values such as Ready+Requested).
                lines.append(
                    'if !data.{p}.IsNull() && !data.{p}.IsUnknown() {{'
                    ' for _, sv_{p} := range data.{p}.Elements() {{'
                    ' if s_{p}, ok := sv_{p}.(types.String); ok && s_{p}.ValueString() != "" {{'
                    ' queryParams.Add("{j}", s_{p}.ValueString()) }} }} }}'.format(p=p, j=j))
            else:
                lines.append(
                    'if !data.{p}.IsNull() && !data.{p}.IsUnknown() && data.{p}.ValueString() != "" {{ queryParams.Set("{j}", data.{p}.ValueString()) }}'.format(
                        p=p, j=j))
        if not lines:
            return '\n' + indent + '// no filter params'
        return ''.join('\n' + indent + line for line in lines)
        return ''.join('\n' + indent + line for line in lines)

    if scalar_items_type is not None:
        elem_go = {'String': 'types.StringType', 'Int64': 'types.Int64Type', 'Bool': 'types.BoolType'}[scalar_items_type]
        read_body = safe_format('''\
\tapiPath := d.client.ResolvePath("{cpath}", {cpparams})
\tqueryParams := url.Values{{}}{filters}
\tvals, err := d.client.ListScalars(ctx, apiPath, queryParams)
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
        if cursor_fields:
            # Use the collection's page schema, with its own summary rows
            # and continuation token, independently of the by-ID response.
            list_read = safe_format('''\
\t\tresult, err := d.client.Get(ctx, apiPath, queryParams)
\t\tif err != nil {{
\t\t\tresp.Diagnostics.AddError("Error listing {tag}", err.Error())
\t\t\treturn
\t\t}}
\t\tdiags := &resp.Diagnostics
\t\t{page_populate}
\t\tif data.Items.IsNull() || data.NextPageToken.IsNull() {{
\t\t\tdiags.AddError("Invalid {tag} page", "Expected {cursor_list_items} and nextPageToken in the response.")
\t\t\treturn
\t\t}}''',
                tag=tag, cursor_list_items=cursor_list_items,
                page_populate='\n\t\t'.join(
                    line for field in cursor_fields for line in go_populate_model_field(field)),
            )
        else:
            list_read = safe_format('''\
\t\titems, err := d.client.List(ctx, apiPath, queryParams)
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
\t\t}}''', tag=tag, items_assign=items_assign,
                populate='\n\t\t'.join(populate_lines + ['_ = diags']) if populate_lines else '_ = diags')
        read_body = safe_format('''\
\tif !data.Id.IsNull() && !data.Id.IsUnknown() && data.Id.ValueString() != "" {{
\t\tapiPath := d.client.ResolvePath("{ipath}", {ipparams})
\t\tqueryParams := url.Values{{}}{id_filters}
\t\tresult, err := d.client.Get(ctx, apiPath, queryParams)
\t\tif err != nil {{
\t\t\tresp.Diagnostics.AddError("Error reading {tag}", err.Error())
\t\t\treturn
\t\t}}
\t\tif result == nil {{
\t\t\tresp.Diagnostics.AddError("{tag} not found", "No resource found with the given id.")
\t\t\treturn
\t\t}}
\t\t// The configured lookup key (an ID or, on endpoints that accept\n\t\t// one, a MAC address) is an input: keep it in state. The\n\t\t// canonical ID is exposed through the response fields.\n\t\t_ = result
\t\tdiags := &resp.Diagnostics
\t\t{populate}
\t}} else if {has_list} {{
\t\tapiPath := d.client.ResolvePath("{cpath}", {cpparams})
\t\tqueryParams := url.Values{{}}{filter_params}
{list_read}
\t}}''',
            ipath=item_path, ipparams=item_path_params, id_filters=_filter_params_code('\n\t\t', route='from_item'),
            cpath=collection_path, cpparams=collection_path_params,
            tag=tag, has_list=str(has_list).lower(),
            list_read=list_read,
            filter_params=_filter_params_code('\n\t\t', route='from_list'),
            populate='\n\t\t'.join(populate_lines + ['_ = diags']) if populate_lines else '_ = diags',
        )
        if not has_list:
            # Item-only lookup: an empty id would fall through both
            # branches and save state without retrieving anything.
            read_body = (
                '\tif data.Id.IsNull() || data.Id.IsUnknown() || data.Id.ValueString() == "" {\n'
                '\t\tresp.Diagnostics.AddError("Missing id", "A non-empty id is required to look up %s.")\n'
                '\t\treturn\n'
                '\t}\n' % tag) + read_body
    elif list_response_is_object:
        # The collection GET returns a single object (e.g. /tenant/current):
        # read it directly, not through the paginated list client. When the
        # response declares an id, expose it — downstream configuration can
        # reference the fetched object's UUID.
        has_response_id = 'id' in (response_schema or {}).get('properties', {})
        id_line = '\tdata.Id = StringFromAPI(result["id"])' if has_response_id else ''
        read_body = safe_format('''\
\tapiPath := d.client.ResolvePath("{cpath}", {cpparams})
\tqueryParams := url.Values{{}}{obj_filters}
\tresult, err := d.client.Get(ctx, apiPath, queryParams)
\tif err != nil {{
\t\tresp.Diagnostics.AddError("Error reading {tag}", err.Error())
\t\treturn
\t}}
\tif result == nil {{
\t\tresp.Diagnostics.AddError("{tag} not found", "The resource does not exist.")
\t\treturn
\t}}
{id_line}
\tdiags := &resp.Diagnostics
\t{populate}''',
            cpath=collection_path, cpparams=collection_path_params, tag=tag,
            obj_filters=_filter_params_code('\n\t', route='from_list'),
            id_line=id_line,
            populate='\n\t'.join(populate_lines + ['_ = diags']) if populate_lines else '_ = diags',
        )
        if has_response_id and not any(
            l.startswith('"id":') for l in schema_attrs_lines
        ):
            # The model gains a computed id attribute for the assignment.
            schema_attrs_lines.insert(0, '"id": schema.StringAttribute{Computed: true, Description: "The resource ID."},')
            struct_fields_lines.insert(0, '\tId types.String `tfsdk:"id"`')
            schema_attrs = '\n\t\t\t'.join(schema_attrs_lines)
            struct_fields = '\n'.join(struct_fields_lines)
    elif has_list:
        read_body = safe_format('''\
\tapiPath := d.client.ResolvePath("{cpath}", {cpparams})
\tqueryParams := url.Values{{}}{filter_params}
\titems, err := d.client.List(ctx, apiPath, queryParams)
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

    groups = group_paths_by_tag(spec, SKIP_PATHS, SKIP_TAGS, tag_to_resource_name,
                                 path_tag_overrides=PATH_TAG_OVERRIDES)

    if not dry_run:
        os.makedirs(output_dir, exist_ok=True)
        # Remove files left over from prior generation runs — the committed
        # scaffolding (client.go, provider.go) is preserved; only generated
        # name patterns are cleaned so renamed or removed resources cannot
        # linger in the provider build.
        for stale_pattern in ('resource_*.go', 'data_source_*.go', 'resources_registry.go'):
            for stale in glob.glob(os.path.join(output_dir, stale_pattern)):
                # Handwritten Go tests live next to the generated files;
                # the ignore rules keep them trackable, and regeneration
                # must not delete them.
                if stale.endswith('_test.go'):
                    continue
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

        # A collection that offers both a single-object POST and a legacy
        # replace-all PUT (e.g. expected-rack) must create through the
        # POST: applying a configuration through the replace-all PUT would
        # delete every object the configuration omits. The analyzer keeps
        # the last-visited verb, so restore the POST explicitly.
        if resource_info.get('create_method') == 'PUT':
            for op in group['operations']:
                if op['method'] == 'POST' and op['path_type'] == 'collection':
                    resource_info['create_method'] = 'POST'
                    body = op['operation'].get('requestBody', {})
                    schema = body.get('content', {}).get('application/json', {}).get('schema', {})
                    if '$ref' in schema:
                        schema = resolve_refs_recursive(spec, schema)
                    resource_info['create_schema'] = schema
                    resource_info['create_response_schema'] = (
                        resource_info.get('create_response_schema'))
                    break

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
        # Health reports ride the read-only Rack/Tray tags but are writable
        # nested resources of their own; the parent stays a data source.
        force_resource = overrides.get('force_resource', False)
        if (is_read_only and not force_resource) or no_resource:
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
