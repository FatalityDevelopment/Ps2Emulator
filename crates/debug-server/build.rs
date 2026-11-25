//! Compiles `proto/ps2debug.proto` with protox (a protobuf compiler in
//! Rust, so no `protoc` install is needed) into the gRPC server and client.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let proto = "../../proto/ps2debug.proto";
    println!("cargo:rerun-if-changed={proto}");
    let files = protox::compile([proto], ["../../proto"])?;
    tonic_prost_build::configure().compile_fds(files)?;
    Ok(())
}
