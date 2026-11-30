fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Shared libraries of module crates (`native_libs` in their ma-registry.yaml)
    // sit next to the executable under target/, and a Linux package installs
    // them as resources into /usr/lib/<productName>/ — keep this in step with
    // `productName` in tauri.conf.json. On macOS tauri-build adds the
    // Frameworks rpath itself, and Windows searches the executable's directory.
    if std::env::var("CARGO_CFG_TARGET_OS")? == "linux" {
        println!("cargo:rustc-link-arg-bins=-Wl,-rpath,$ORIGIN");
        println!("cargo:rustc-link-arg-bins=-Wl,-rpath,$ORIGIN/../lib/Modular Agent");
    }
    tauri_build::build();
    Ok(())
}
