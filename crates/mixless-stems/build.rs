fn main() {
    println!("cargo:rustc-check-cfg=cfg(stems_ort)");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let intel_macos =
        target_os == "macos" && std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("x86_64");
    if !intel_macos {
        println!("cargo:rustc-cfg=stems_ort");
    }
    if target_os == "macos" {
        println!("cargo:rustc-link-lib=framework=Accelerate");
    }
}
