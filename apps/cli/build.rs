fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Module crates that link a shared library (`native_libs` in their
    // ma-registry.yaml) copy it next to the executable. Windows searches that
    // directory on its own; Linux and macOS only through an rpath.
    match std::env::var("CARGO_CFG_TARGET_OS")?.as_str() {
        "linux" => println!("cargo:rustc-link-arg-bins=-Wl,-rpath,$ORIGIN"),
        "macos" => println!("cargo:rustc-link-arg-bins=-Wl,-rpath,@executable_path"),
        _ => {}
    }
    Ok(())
}
