//! Generates gRPC bindings for `proto/walletrpc` (zcash/lightwallet-protocol main 04ebce12) into `OUT_DIR`.
//!
//! - `protox` compiles the definitions (no `protoc` needed on the build host)
//! - Server stubs only with `experimental` (mock indexers)

const INCLUDE_DIR: &str = "proto/walletrpc";
const DEFINITIONS: [&str; 2] = [
    "proto/walletrpc/service.proto",
    "proto/walletrpc/compact_formats.proto",
];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed={INCLUDE_DIR}");

    let descriptors = protox::compile(DEFINITIONS, [INCLUDE_DIR])?;
    // read back by `json_call` (JSON ↔ protobuf by reflection)
    let embedded = std::path::Path::new(&std::env::var("OUT_DIR")?).join("walletrpc.fds");
    std::fs::write(
        embedded,
        protox::prost::Message::encode_to_vec(&descriptors),
    )?;
    let serves_mock_indexers = std::env::var_os("CARGO_FEATURE_EXPERIMENTAL").is_some();
    tonic_prost_build::configure()
        .build_server(serves_mock_indexers)
        .compile_well_known_types(true)
        .compile_fds(descriptors)?;

    Ok(())
}
