//! Compiles `proto/ps2debug.proto` with protox (no `protoc` needed): the
//! control channel serves its `Online` and `Network` services.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = "../../proto";
    println!("cargo:rerun-if-changed={root}/ps2debug.proto");
    let files = protox::compile(["ps2debug.proto"], [root])?;
    tonic_prost_build::configure().compile_fds(files)?;
    Ok(())
}
