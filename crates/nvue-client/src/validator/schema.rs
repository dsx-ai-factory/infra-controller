use std::collections::{HashSet, VecDeque};
use std::iter;
use std::str::FromStr;

use jsonschema::json::{Json, Node, SerdeJson};
use jsonschema::paths::Location;
use jsonschema::{Keyword, ValidationError, Validator};
use serde_json::{Map, Value, json};

/// Identifies an NVUE configuration schema shipped with this crate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NvueImplementation {
    Hbn3_2_3,
    Hbn3_6_0,
    Hbn4_0_0rc,
    // New implementations should also be added to the `ALL_IMPLEMENTATIONS`
    // array below so that they can be validated at build time.
}

impl NvueImplementation {
    pub const ALL_IMPLEMENTATIONS: &[Self] = &[Self::Hbn3_2_3, Self::Hbn3_6_0, Self::Hbn4_0_0rc];

    /// Returns the bundled root PATCH Schema Object as JSON text.
    pub fn config_schema(self) -> &'static str {
        match self {
            Self::Hbn3_2_3 => include_str!("../../schemas/hbn-3.2.3.json"),
            Self::Hbn3_6_0 => include_str!("../../schemas/hbn-3.6.0.json"),
            Self::Hbn4_0_0rc => include_str!("../../schemas/hbn-4.0.0.omalign.1.4.json"),
        }
    }
}

/// A normalized NVUE Schema Object ready for compilation.
pub(super) struct ConfigSchema(Value);

impl ConfigSchema {
    /// Constructs a config schema from a Schema Object (which should be
    /// extracted from the full OpenAPI spec).
    ///
    /// # Errors
    ///
    /// Returns an error if the value is not an object or contains an external reference.
    pub(super) fn from_json_value(mut value: Value) -> Result<Self, ConfigSchemaError> {
        let root = value
            .as_object_mut()
            .ok_or(ConfigSchemaError::InvalidSchema(
                "expected an NVUE Schema Object",
            ))?;
        let mut pending = vec![root];
        while let Some(object) = pending.pop() {
            translate_nullable_compat(object);
            remove_empty_allof(object);

            // Repeat the above for any nested subschemas.
            pending.extend(iter_subschemas_mut(object));
        }
        Ok(Self(value))
    }

    fn into_inner(self) -> Value {
        let Self(value) = self;
        value
    }

    /// Compiles the schema without retrieving external resources.
    ///
    /// # Errors
    ///
    /// Returns an error if the schema is invalid or its references cannot be resolved.
    pub(super) fn compile(self) -> Result<Validator, ConfigSchemaError> {
        let schema = self.into_inner();
        let options = jsonschema::draft4::options().offline();
        // Pre-dereferencing the schema here allows us to write much simpler
        // keyword validators.
        let schema = options.dereference(&schema)?;

        options
            .should_validate_formats(true)
            .with_keyword("x-propertyNames", property_names_factory)
            .with_keyword("x-unevaluatedProperties", unevaluated_properties_factory)
            .build(&schema)
            .map_err(|error| ConfigSchemaError::Compile(Box::new(error)))
    }
}

// Return a mutable iterator over all of the subschemas named directly or
// recursively from this schema object.
fn iter_subschemas_mut(
    object: &mut Map<String, Value>,
) -> impl Iterator<Item = &mut Map<String, Value>> {
    enum Children<'a> {
        Sequence(std::slice::IterMut<'a, Value>),
        Named(serde_json::map::ValuesMut<'a>),
        Empty,
    }

    object
        .iter_mut()
        .flat_map(|(key, value)| {
            let mut children = match (key.as_str(), value) {
                ("allOf" | "anyOf" | "oneOf" | "items", Value::Array(children)) => {
                    Children::Sequence(children.iter_mut())
                }
                (
                    "definitions" | "dependencies" | "patternProperties" | "properties",
                    Value::Object(children),
                ) => Children::Named(children.values_mut()),
                (
                    "items"
                    | "additionalItems"
                    | "additionalProperties"
                    | "not"
                    | "x-propertyNames",
                    schema @ Value::Object(_),
                ) => Children::Sequence(std::slice::from_mut(schema).iter_mut()),
                _ => Children::Empty,
            };
            iter::from_fn(move || match &mut children {
                Children::Sequence(children) => children.next(),
                Children::Named(children) => children.next(),
                Children::Empty => None,
            })
        })
        .filter_map(Value::as_object_mut)
}

// NVUE emits empty `allOf` arrays. They impose no constraints but are invalid
// in Draft 4.
fn remove_empty_allof(object: &mut Map<String, Value>) {
    if object
        .get("allOf")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty)
    {
        object.remove("allOf");
    }
}

// NVUE uses "nullable: true" to indicate a value can be nulled. The Draft
// 4 validator doesn't support this, so we reimplement it in terms it does
// understand.
fn translate_nullable_compat(object: &mut Map<String, Value>) {
    if object.get("nullable").and_then(Value::as_bool) == Some(true) {
        if let Some(type_value) = object.get_mut("type") {
            match type_value {
                Value::String(name) if name != "null" => *type_value = json!([name, "null"]),
                Value::Array(names)
                    if !names.is_empty() && !names.iter().any(|name| name == "null") =>
                {
                    names.push(json!("null"));
                }
                _ => {}
            }
        }
        if let Some(values) = object.get_mut("enum").and_then(Value::as_array_mut)
            && !values.is_empty()
            && !values.iter().any(Value::is_null)
        {
            values.push(Value::Null);
        }
    }
}

impl FromStr for ConfigSchema {
    type Err = ConfigSchemaError;

    fn from_str(contents: &str) -> Result<Self, Self::Err> {
        serde_json::from_str(contents)
            .map_err(ConfigSchemaError::InvalidJson)
            .and_then(Self::from_json_value)
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConfigSchemaError {
    #[error("NVUE schema is not valid JSON: {0}")]
    InvalidJson(#[from] serde_json::Error),
    #[error(
        // xtask:allow-error-case
        "could not resolve a schema reference; bundle references into the Schema Object first: {0}"
    )]
    Reference(#[from] jsonschema::ReferencingError),
    #[error("could not compile the NVUE schema at {path}: {0}", path = .0.schema_path())]
    Compile(#[source] Box<ValidationError<'static>>),
    #[error("invalid NVUE schema: {0}")]
    InvalidSchema(&'static str),
}

// Create a validator for x-propertyNames specific to this schema location.
fn property_names_factory<'a>(
    _parent: &'a Map<String, Value>,
    schema: &'a Value,
    _path: Location,
) -> Result<Box<dyn for<'instance> Keyword<'instance>>, ValidationError<'a>> {
    if !schema.is_object() && !schema.is_boolean() {
        return Err(ValidationError::custom("expected a property-name schema"));
    }
    let validator = jsonschema::draft4::options()
        .offline()
        .should_validate_formats(true)
        .build(schema)?;
    Ok(Box::new(ObjectKeyValidator::MatchSchema(validator)))
}

// Create a validator for x-unevaluatedProperties specific to this schema
// location.
fn unevaluated_properties_factory<'a>(
    parent: &'a Map<String, Value>,
    setting: &'a Value,
    _path: Location,
) -> Result<Box<dyn for<'instance> Keyword<'instance>>, ValidationError<'a>> {
    let allowed_keys = match setting {
        Value::Bool(false) => {
            // `x-unevaluatedProperties: false` means we need to ensure that
            // unspecified fields are strictly rejected. The set of names for
            // the allowed fields comes from all of the subschemas. However, if
            // any of the subschemas allow additional properties (which can be
            // arbitrarily named), this effectively means any keyword is allowed
            // again.
            //
            // Note that our behavior is stricter than what NVUE's validator
            // for this implements. NVUE just checks for the existence of
            // the "additionalProperties" key without correctly handling the
            // "false" case. In other words, we've opted not to be bug-for-bug
            // compatible with the NVUE validator. In practice, this isn't
            // likely to matter one way or the other because none of the schemas
            // we've seen use `additionalProperties: false` anywhere.
            let schemas = find_applicator_subschemas(parent);
            if schemas.iter().any(|schema| {
                let additional_properties = schema.get("additionalProperties");
                matches!(
                    additional_properties,
                    Some(Value::Bool(true) | Value::Object(_))
                )
            }) {
                None
            } else {
                Some(collect_property_names(&schemas))
            }
        }
        _ => None,
    };
    let rule = allowed_keys.map_or(ObjectKeyValidator::NoOp, ObjectKeyValidator::AllowOnly);
    Ok(Box::new(rule))
}

// Recursively find all of the subschemas referred to by an applicator keyword.
fn find_applicator_subschemas(schema: &Map<String, Value>) -> Vec<&Map<String, Value>> {
    let mut pending = VecDeque::from([schema]);
    iter::from_fn(move || {
        let schema = pending.pop_front()?;
        pending.extend(
            ["allOf", "anyOf", "oneOf"]
                .into_iter()
                .filter_map(|keyword| schema.get(keyword).and_then(Value::as_array))
                .flatten()
                .filter_map(Value::as_object),
        );
        Some(schema)
    })
    .collect()
}

// Get all of the property names referred to in the list of schemas.
fn collect_property_names(schemas: &[&Map<String, Value>]) -> HashSet<String> {
    schemas
        .iter()
        .filter_map(|schema| schema.get("properties").and_then(Value::as_object))
        .flat_map(Map::keys)
        .cloned()
        .collect()
}

enum ObjectKeyValidator {
    // Validate each key using the inner validator.
    MatchSchema(Validator),

    // Require keys to match a member of the set.
    AllowOnly(HashSet<String>),

    // Don't validate anything about the keys.
    NoOp,
}

impl ObjectKeyValidator {
    fn first_invalid_key<'a>(&self, value: &'a Value) -> Option<&'a str> {
        match self {
            Self::NoOp => None,
            validator => iter_object_keys(value).find(|key| validator.is_key_invalid(key)),
        }
    }

    fn is_key_invalid(&self, key: &str) -> bool {
        match self {
            ObjectKeyValidator::MatchSchema(validator) => !key_matches_schema(validator, key),
            ObjectKeyValidator::AllowOnly(key_set) => !key_set.contains(key),
            ObjectKeyValidator::NoOp => false,
        }
    }
}

impl<'a> Keyword<'a> for ObjectKeyValidator {
    fn iter_errors(&self, value: &'a Value) -> Box<dyn Iterator<Item = ValidationError<'a>> + 'a> {
        let errors = match self {
            ObjectKeyValidator::NoOp => vec![],
            _ => iter_object_keys(value)
                .filter(|key| self.is_key_invalid(key))
                .map(ValidationError::custom)
                .collect(),
        };
        Box::new(errors.into_iter())
    }

    fn validate(&self, value: &'a Value) -> Result<(), ValidationError<'a>> {
        match self.first_invalid_key(value) {
            Some(key) => Err(ValidationError::custom(key)),
            None => Ok(()),
        }
    }

    fn is_valid(&self, value: &'a Value) -> bool {
        self.first_invalid_key(value).is_none()
    }
}

fn iter_object_keys(value: &Value) -> impl Iterator<Item = &str> {
    use jsonschema::json::Object;

    Node::as_object(&value)
        .into_iter()
        .flat_map(|object| object.members())
        .map(|(key, _)| key)
}

fn key_matches_schema(validator: &Validator, key: &str) -> bool {
    SerdeJson::with_string_node(&mut (), key, |name| validator.is_valid(name))
}
