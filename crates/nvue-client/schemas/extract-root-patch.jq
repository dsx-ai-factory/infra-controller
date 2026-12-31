def strip_schema_docs:
  if type != "object" then .
  else
    del(.description, .title)
    | with_entries(
        .key as $key
        | if (["allOf", "anyOf", "oneOf"] | index($key)) or ($key == "items" and (.value | type) == "array") then
          .value |= map(strip_schema_docs)
        elif ["definitions", "dependencies", "properties", "patternProperties"] | index($key) then
          .value |= map_values(strip_schema_docs)
        elif ["additionalItems", "additionalProperties", "items", "not", "x-propertyNames"] | index($key) then
          .value |= strip_schema_docs
        else .
        end
      )
  end;

.paths["/"].patch.requestBody.content["application/json"].schema
| if type == "object" then strip_schema_docs
  else error("expected an OpenAPI Schema Object for the root PATCH JSON request")
  end
