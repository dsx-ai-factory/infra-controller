# NVUE configuration schemas

This directory holds NVUE configuration schemas. They can be used to validate
the data used as the payload of the `PATCH` operation on a config revision
(this is the same schema as the data nested under `set:` in the startup
configuration).

These are subsets of the full NVUE OpenAPI schema. The OpenAPI schema can be
retrieved from a running NVUE server with `GET /nvue_v1/openapi.json`.

## Extracting a configuration schema

The input for this procedure is the full OpenAPI spec after NVUE has pruned it.
This can be retrieved from a running NVUE server with `GET /nvue_v1/openapi.json`.

```bash
jq -ecS -f "$schema_dir/extract-root-patch.jq" < ${INFILE} > ${OUTFILE}
```

The extractor removes `description` and `title` annotations from schema nodes;
it does not change configuration property names or literal values.
