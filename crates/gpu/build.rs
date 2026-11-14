//! Compiles the WGSL compute shaders in `shaders/` to SPIR-V with naga,
//! validating them on the way (so CI checks every shader without a GPU).

use std::{env, fs, path::Path};

use naga::{
    back::spv,
    valid::{Capabilities, ValidationFlags, Validator},
};

fn main() {
    let out = env::var("OUT_DIR").expect("cargo sets OUT_DIR");
    let shaders = Path::new("shaders");
    println!("cargo::rerun-if-changed=shaders");
    let mut entries: Vec<_> = fs::read_dir(shaders).expect("shaders/ exists").flatten().collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "wgsl") {
            continue;
        }
        let source = fs::read_to_string(&path).expect("readable shader");
        let name = path.display();
        let module = naga::front::wgsl::parse_str(&source)
            .unwrap_or_else(|e| panic!("{name}: {}", e.emit_to_string(&source)));
        let capabilities = Capabilities::IMMEDIATES | Capabilities::SHADER_INT64;
        let info = Validator::new(ValidationFlags::all(), capabilities)
            .validate(&module)
            .unwrap_or_else(|e| panic!("{name}: {}", e.emit_to_string(&source)));
        let options = spv::Options { lang_version: (1, 3), ..spv::Options::default() };
        let pipeline = spv::PipelineOptions {
            shader_stage: naga::ShaderStage::Compute,
            entry_point: "main".into(),
        };
        let words = spv::write_vec(&module, &info, &options, Some(&pipeline))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let stem = path.file_stem().expect("a file name").to_string_lossy();
        fs::write(Path::new(&out).join(format!("{stem}.spv")), bytes).expect("writable OUT_DIR");
    }
}
