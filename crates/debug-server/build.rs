//! Compiles the protocols with protox (a protobuf compiler in Rust, so no
//! `protoc` install is needed) into gRPC servers and clients:
//! `proto/ps2debug.proto`, the PS2 protocol, and `proto/consoledbg/v1/*`,
//! the Console Debug Protocol (CDP) shared by every emulator Code Designer
//! Studio drives. The CDP files are a copy of the console-debug-protocol
//! repository's; change them there first.

const CDP: [&str; 7] = [
    "consoledbg/v1/common.proto",
    "consoledbg/v1/target.proto",
    "consoledbg/v1/session.proto",
    "consoledbg/v1/debug.proto",
    "consoledbg/v1/media.proto",
    "consoledbg/v1/devices.proto",
    "consoledbg/v1/analysis.proto",
];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = "../../proto";
    println!("cargo:rerun-if-changed={root}");
    let files = std::iter::once("ps2debug.proto").chain(CDP);
    let files = protox::compile(files, [root])?;
    tonic_prost_build::configure().compile_fds(files)?;
    Ok(())
}
