use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let source = "src/engine/store/error_context.wat";
    println!("cargo:rerun-if-changed={source}");
    let output = PathBuf::from(std::env::var_os("OUT_DIR").ok_or("Cargo did not supply OUT_DIR")?)
        .join("error_context.wasm");
    std::fs::write(output, wat::parse_file(source)?)?;
    Ok(())
}
