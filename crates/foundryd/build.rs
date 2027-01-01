fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out_dir = std::env::var("OUT_DIR")?;
    tonic_prost_build::configure()
        .type_attribute(
            "foundry.ExecutiveExchange",
            "#[derive(serde::Serialize, serde::Deserialize)] #[serde(default)]",
        )
        .type_attribute(
            "foundry.ExecutiveInvestigation",
            "#[derive(serde::Serialize, serde::Deserialize)] #[serde(default)]",
        )
        .type_attribute(
            "foundry.ExecutiveUpdate",
            "#[derive(serde::Serialize, serde::Deserialize)] #[serde(default)]",
        )
        .type_attribute(
            "foundry.ExecutiveQuestion",
            "#[derive(serde::Serialize, serde::Deserialize)] #[serde(default)]",
        )
        .type_attribute(
            "foundry.ExecutiveOption",
            "#[derive(serde::Serialize, serde::Deserialize)] #[serde(default)]",
        )
        .file_descriptor_set_path(format!("{out_dir}/foundry_descriptor.bin"))
        .compile_protos(&["../../proto/foundry.proto"], &["../../proto"])?;
    Ok(())
}
