use std::fmt;

use jsonschema::error::{TypeKind, ValidationErrorKind, ValidationErrorParts};
use jsonschema::{ValidationError, Validator};
use serde_json::Value;

mod schema;

use schema::ConfigSchema;
pub use schema::{ConfigSchemaError, NvueImplementation};

/// A reusable validator for NVUE configurations.
///
/// Note that this validator does not currently implement the custom format
/// checks that the real NVUE implementation has (e.g. `ipv4-prefix`,
/// `ip-port-range`, `interface-name`). This means we're validating the config
/// _shape_, leaving some of the values unchecked.
#[derive(Debug)]
pub struct ConfigValidator(Validator);

impl ConfigValidator {
    /// Constructs a validator for a supported NVUE implementation.
    ///
    /// # Panics
    ///
    /// Panics if a bundled schema fails to compile at runtime. The build script
    /// validates all of the bundled schema using the same logic, so in practice
    /// this panic shouldn't be possible.
    pub fn new(nvue_implementation: NvueImplementation) -> Self {
        nvue_implementation
            .config_schema()
            .parse::<ConfigSchema>()
            .and_then(ConfigSchema::compile)
            .map(Self)
            .expect("bundled NVUE schemas must compile")
    }

    /// Compiles a self-contained NVUE Schema Object.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid schema, or one that references remote
    /// schemas.
    pub fn from_schema(schema: Value) -> Result<Self, ConfigSchemaError> {
        ConfigSchema::from_json_value(schema)
            .and_then(ConfigSchema::compile)
            .map(Self)
    }

    /// Build a config validator using an NVUE OpenAPI spec. This will look
    /// for the configuration (aka "root patch") schema object and construct
    /// the validator from there.
    ///
    /// # Errors
    ///
    /// Returns an error if the schema is missing, invalid, or references other
    /// parts of the document. Bundle such references into the Schema Object first.
    pub fn from_openapi(mut document: Value) -> Result<Self, ConfigSchemaError> {
        let schema = document
            .pointer_mut("/paths/~1/patch/requestBody/content/application~1json/schema")
            .ok_or(ConfigSchemaError::InvalidSchema(
                "missing JSON schema for the OpenAPI root PATCH request",
            ))?;
        Self::from_schema(schema.take())
    }

    /// Validates an NVUE configuration against the schema.
    pub fn validate(&self, config: &Value) -> Result<(), ConfigValidationError> {
        let violations = self
            .0
            .iter_errors(config)
            .map(ConfigViolation::from)
            .collect::<Vec<_>>();
        if violations.is_empty() {
            Ok(())
        } else {
            Err(ConfigValidationError { violations })
        }
    }
}

/// Reports the schema assertions that failed for a configuration.
#[derive(Debug, thiserror::Error)]
#[error("NVUE configuration failed validation ({} violations)", .violations.len())]
pub struct ConfigValidationError {
    pub violations: Vec<ConfigViolation>,
}

/// A failed schema assertion at a configuration instance path.
#[derive(Debug, Eq, PartialEq)]
pub struct ConfigViolation {
    /// A JSON Pointer into the configuration. An empty pointer denotes the root.
    pub instance_path: String,
    /// The schema keyword that rejected the input.
    pub keyword: String,
    /// A readable explanation based on schema constraints.
    pub reason: String,
    /// When a schema object is defined in terms of alternatives (e.g. oneOf),
    /// all of them will have failed to validate. The outer list enumerates
    /// the alternatives, and the inner lists contain the violations for that
    /// alternative.
    pub alternatives: Vec<Vec<ConfigViolation>>,
}

impl ConfigViolation {
    fn fmt_indented(&self, formatter: &mut fmt::Formatter<'_>, indent: usize) -> fmt::Result {
        write!(
            formatter,
            "{space:indent$}{:?}: {}",
            self.instance_path,
            self.reason,
            space = ""
        )?;
        for (index, branch) in self.alternatives.iter().enumerate() {
            write!(
                formatter,
                "\n{space:width$}Alternative {}:",
                index + 1,
                space = "",
                width = indent + 2
            )?;
            for violation in branch {
                writeln!(formatter)?;
                violation.fmt_indented(formatter, indent + 4)?;
            }
        }
        Ok(())
    }
}

impl From<ValidationError<'_>> for ConfigViolation {
    fn from(error: ValidationError<'_>) -> Self {
        // Note that this conversion is intentionally lossy; we're not using all
        // of the ValidationErrorParts fields, just the ones we need to produce
        // meaningful errors. In particular we're specifically not including the
        // offending value, which in rare cases can contain a secret.
        let ValidationErrorParts {
            instance_path,
            kind,
            ..
        } = error.into_parts();
        let instance_path = match &kind {
            ValidationErrorKind::Custom { message, .. } => {
                instance_path.join(message.as_str()).to_string()
            }
            _ => instance_path.to_string(),
        };
        let keyword = kind.keyword().to_owned();
        let reason = violation_reason(&kind);
        let alternatives = match kind {
            ValidationErrorKind::AnyOf { context }
            | ValidationErrorKind::OneOfNotValid { context } => context
                .into_iter()
                .map(|branch| branch.into_iter().map(Self::from).collect())
                .collect(),
            _ => Vec::new(),
        };
        Self {
            instance_path,
            keyword,
            reason,
            alternatives,
        }
    }
}

impl fmt::Display for ConfigViolation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.fmt_indented(formatter, 0)
    }
}

fn violation_reason(kind: &ValidationErrorKind) -> String {
    match kind {
        ValidationErrorKind::Enum { options } => format!("Expected one of {options}"),
        ValidationErrorKind::Constant { expected_value } => format!("Expected {expected_value}"),
        ValidationErrorKind::Type {
            kind: TypeKind::Single(expected),
        } => format!("Expected type {expected}"),
        ValidationErrorKind::Type {
            kind: TypeKind::Multiple(expected),
        } => {
            let types = expected
                .iter()
                .map(|kind| kind.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            format!("Expected one of these types: {types}")
        }
        ValidationErrorKind::Required { property } => {
            format!("Missing required property {property}")
        }
        ValidationErrorKind::Format { format } => format!("Expected format {format:?}"),
        ValidationErrorKind::Pattern { pattern } => {
            format!("Expected a match for pattern {pattern:?}")
        }
        ValidationErrorKind::Minimum { limit } => format!("Expected a value at least {limit}"),
        ValidationErrorKind::Maximum { limit } => format!("Expected a value at most {limit}"),
        ValidationErrorKind::ExclusiveMinimum { limit } => {
            format!("Expected a value greater than {limit}")
        }
        ValidationErrorKind::ExclusiveMaximum { limit } => {
            format!("Expected a value less than {limit}")
        }
        ValidationErrorKind::Custom { keyword, .. } if keyword == "x-unevaluatedProperties" => {
            "Unknown property".to_owned()
        }
        ValidationErrorKind::Custom { keyword, .. } if keyword == "x-propertyNames" => {
            "Invalid property name".to_owned()
        }
        ValidationErrorKind::AdditionalProperties { .. }
        | ValidationErrorKind::UnevaluatedProperties { .. } => {
            "Unexpected properties are not allowed".to_owned()
        }
        ValidationErrorKind::PropertyNames { .. } => "Invalid property name".to_owned(),
        ValidationErrorKind::AnyOf { .. } | ValidationErrorKind::OneOfNotValid { .. } => {
            "No schema alternative matched".to_owned()
        }
        ValidationErrorKind::OneOfMultipleValid { .. } => {
            "More than one schema alternative matched; expected exactly one".to_owned()
        }
        _ => format!("Value does not satisfy the {} constraint", kind.keyword()),
    }
}
