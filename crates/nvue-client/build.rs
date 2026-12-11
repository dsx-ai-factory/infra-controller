#[cfg(feature = "validator")]
#[expect(dead_code, unreachable_pub)]
#[path = "src/validator/schema.rs"]
mod schema;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    #[cfg(feature = "validator")]
    {
        use schema::{ConfigSchema, NvueImplementation};

        println!("cargo:rerun-if-changed=src/validator/schema.rs");
        println!("cargo:rerun-if-changed=schemas");

        for implementation in NvueImplementation::ALL_IMPLEMENTATIONS {
            implementation
                .config_schema()
                .parse::<ConfigSchema>()
                .and_then(ConfigSchema::compile)
                .unwrap_or_else(|error| {
                    panic!("invalid bundled {implementation:?} schema: {error}")
                });
        }
    }
}
